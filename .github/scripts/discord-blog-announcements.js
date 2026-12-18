const { execFileSync } = require("node:child_process");

const feedUrl = "https://vector.dev/blog/index.xml";
const stateRef = "refs/heads/discord-blog-announcement-state";
const stateFile = "discord-blog-announced.json";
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

function loadState() {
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

function saveState(head, announced, headline) {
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

async function announce(webhook, xml, { item, url }) {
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
  const embed = { title: Array.from(title).slice(0, 128).join(""), url };
  if (description.length > 0) {
    embed.description = description.length > 1000 ? description.slice(0, 1000).join("") + "…" : excerpt;
  }
  const response = await fetch(webhook, {
    method: "POST",
    redirect: "error",
    headers: { "Content-Type": "application/json" },
    signal: AbortSignal.timeout(30_000),
    body: JSON.stringify({
      username: "Vector Announcements",
      allowed_mentions: { parse: [] },
      embeds: [embed]
    })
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

async function main() {
  if (!process.env.DISCORD_WEBHOOK_URL) {
    throw new Error("DISCORD_ANNOUNCEMENTS_WEBHOOK_URL is not configured.");
  }
  const webhook = new URL(process.env.DISCORD_WEBHOOK_URL);
  webhook.searchParams.set("wait", "true");
  const { xml, posts } = await readFeed();
  const state = loadState();

  if (!state?.file) {
    const head = state?.oid ?? process.env.GITHUB_SHA;
    if (!state) {
      githubApi([`repos/${repository}/git/refs`, "--method", "POST"], { ref: stateRef, sha: head });
    }
    const baseline = new Set(posts.map(({ url }) => url));
    saveState(head, baseline, "Initialize Discord blog announcement state");
    console.log(`Recorded ${baseline.size} existing blog posts without announcing them.`);
    return;
  }

  const urls = JSON.parse(state.file.object.text);
  if (!Array.isArray(urls) || urls.length === 0 || !urls.every((url) => typeof url === "string")) {
    throw new Error("Invalid Discord blog announcement state.");
  }
  const announced = new Set(urls);
  let head = state.oid;
  for (const post of posts) {
    if (announced.has(post.url)) {
      continue;
    }
    await announce(webhook, xml, post);
    announced.add(post.url);
    head = saveState(head, announced, "Record Discord blog announcement");
  }
}

main().catch((error) => {
  console.error(error.message);
  process.exitCode = 1;
});
