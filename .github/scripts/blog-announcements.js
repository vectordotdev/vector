const { execFileSync } = require("node:child_process");

const feedUrl = "https://vector.dev/blog/index.xml";
const repository = process.env.GITHUB_REPOSITORY;

function githubApi(args, input) {
  return JSON.parse(
    execFileSync("gh", ["api", ...args, "--input", "-"], {
      input: JSON.stringify(input),
      encoding: "utf8",
      timeout: 30_000
    })
  );
}

function graphql(query, variables) {
  const result = githubApi(["graphql"], { query, variables });
  if (!result.data || result.errors?.length) {
    throw new Error("The GitHub GraphQL operation failed.");
  }
  return result.data;
}

function loadState(stateRef, stateFile) {
  const [owner, name] = repository.split("/");
  const data = graphql(
    `
      query ($owner: String!, $name: String!, $ref: String!, $path: String!) {
        repository(owner: $owner, name: $name) {
          ref(qualifiedName: $ref) {
            target {
              ... on Commit {
                oid
                file(path: $path) {
                  object {
                    ... on Blob {
                      text
                    }
                  }
                }
              }
            }
          }
        }
      }
    `,
    { owner, name, ref: stateRef, path: stateFile }
  );
  return data.repository.ref?.target;
}

function saveState(stateRef, stateFile, head, announced, headline) {
  const state = JSON.stringify([...announced].sort(), null, 2) + "\n";
  // GitHub signs commits made with createCommitOnBranch.
  const data = graphql(
    `
      mutation ($input: CreateCommitOnBranchInput!) {
        createCommitOnBranch(input: $input) {
          commit {
            oid
          }
        }
      }
    `,
    {
      input: {
        branch: { repositoryNameWithOwner: repository, refName: stateRef },
        expectedHeadOid: head,
        message: { headline },
        fileChanges: { additions: [{ path: stateFile, contents: Buffer.from(state).toString("base64") }] }
      }
    }
  );
  return data.createCommitOnBranch.commit.oid;
}

function xpath(input, expression, options = []) {
  return execFileSync("xmllint", ["--nonet", ...options, "--xpath", expression, "-"], {
    input,
    encoding: "utf8",
    stdio: ["pipe", "pipe", "pipe"],
    timeout: 10_000
  }).trim();
}

async function readFeed() {
  const response = await fetch(feedUrl, { signal: AbortSignal.timeout(30_000) });
  if (!response.ok) {
    throw new Error(`Blog feed returned HTTP ${response.status}.`);
  }

  const xml = await response.text();
  const count = Number(xpath(xml, "count(/rss/channel/item)"));
  if (!Number.isInteger(count) || count < 1) {
    throw new Error("The blog feed has no RSS entries.");
  }

  const posts = [];
  // Hugo lists the newest posts first. Announce a batch in the order it was published.
  for (let index = count; index >= 1; index--) {
    const item = `/rss/channel/item[${index}]`;
    const url = new URL(xpath(xml, `string(${item}/link)`));
    if (url.origin !== "https://vector.dev" || !/^\/blog\/.+/.test(url.pathname)) {
      throw new Error("The RSS entry does not link to a Vector blog post.");
    }
    posts.push({ item, url: url.origin + url.pathname });
  }
  return { xml, posts };
}

function readPost(xml, { item, url }) {
  const title = xpath(xml, `string(${item}/title)`);
  if (!title) {
    throw new Error(`The RSS entry for ${url} has no title.`);
  }
  const html = xpath(xml, `string(${item}/description)`);
  const excerpt = xpath(
    `<html><head><meta http-equiv="Content-Type" content="text/html; charset=UTF-8"></head><body>${html}</body></html>`,
    "normalize-space(string((//p)[1]))",
    ["--html", "--nowarning"]
  );
  const description = Array.from(excerpt);
  return {
    url,
    title: Array.from(title).slice(0, 128).join(""),
    description: description.length > 1000 ? description.slice(0, 1000).join("") + "…" : excerpt
  };
}

function sendWebhook(webhook, payload) {
  return fetch(webhook, {
    method: "POST",
    redirect: "error",
    headers: { "Content-Type": "application/json" },
    signal: AbortSignal.timeout(30_000),
    body: JSON.stringify(payload)
  });
}

async function announceDiscord(webhook, { title, url, description }) {
  webhook.searchParams.set("wait", "true");
  const embed = description ? { title, url, description } : { title, url };
  const response = await sendWebhook(webhook, {
    username: "Vector Announcements",
    allowed_mentions: { parse: [] },
    embeds: [embed]
  });
  if (!response.ok) {
    throw new Error(`Discord returned HTTP ${response.status} for ${url}.`);
  }
  const { id } = await response.json();
  if (!id) {
    throw new Error(`Discord did not return a message ID for ${url}.`);
  }
  console.log(`Discord accepted ${url} (message ${id}).`);
}

function escapeSlack(text) {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

async function announceSlack(webhook, { title, url, description }) {
  const link = `<${escapeSlack(url.replaceAll("|", "%7C"))}|Read on vector.dev>`;
  const response = await sendWebhook(webhook, {
    text: `${escapeSlack(title)}\n${link}`,
    unfurl_links: false,
    unfurl_media: false,
    blocks: [
      { type: "section", text: { type: "plain_text", text: [title, description].filter(Boolean).join("\n\n") } },
      { type: "section", text: { type: "mrkdwn", text: link, verbatim: true } }
    ]
  });
  if (!response.ok || (await response.text()).trim() !== "ok") {
    throw new Error(`Slack did not confirm delivery for ${url} (HTTP ${response.status}).`);
  }
  console.log(`Slack accepted ${url}.`);
}

async function main() {
  const destinations = {
    discord: { name: "Discord", secret: "DISCORD_ANNOUNCEMENTS_WEBHOOK_URL", send: announceDiscord },
    slack: { name: "Slack", secret: "SLACK_BLOG_ANNOUNCEMENTS_WEBHOOK_URL", send: announceSlack, optional: true }
  };
  const destination = process.argv[2];
  if (!Object.hasOwn(destinations, destination)) {
    throw new Error("Expected a blog announcement destination of discord or slack.");
  }
  const { name, secret, send, optional } = destinations[destination];
  const webhookUrl = process.env[secret];
  if (!webhookUrl) {
    const message = `${secret} is not configured.`;
    if (optional) {
      console.log(message);
      return;
    }
    throw new Error(message);
  }
  const webhook = new URL(webhookUrl);
  const stateRef = `refs/heads/${destination}-blog-announcement-state`;
  const stateFile = `${destination}-blog-announced.json`;
  const { xml, posts } = await readFeed();
  const state = loadState(stateRef, stateFile);

  if (!state?.file) {
    const head = state?.oid ?? process.env.GITHUB_SHA;
    if (!state) {
      githubApi([`repos/${repository}/git/refs`, "--method", "POST"], { ref: stateRef, sha: head });
    }
    const baseline = new Set(posts.map(({ url }) => url));
    saveState(stateRef, stateFile, head, baseline, `Initialize ${name} blog announcement state`);
    console.log(`Recorded ${baseline.size} existing blog posts without announcing them.`);
    return;
  }

  const urls = JSON.parse(state.file.object.text);
  if (!Array.isArray(urls) || urls.length === 0 || !urls.every((url) => typeof url === "string")) {
    throw new Error(`Invalid ${name} blog announcement state.`);
  }
  const announced = new Set(urls);
  let head = state.oid;
  for (const post of posts) {
    if (announced.has(post.url)) {
      continue;
    }
    await send(webhook, readPost(xml, post));
    announced.add(post.url);
    head = saveState(stateRef, stateFile, head, announced, `Record ${name} blog announcement`);
  }
}

main().catch((error) => {
  console.error(error.message);
  process.exitCode = 1;
});
