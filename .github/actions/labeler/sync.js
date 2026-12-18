const fs = require("fs");

// Globs support `**`, `*`, and `?` and match dotfiles. Anything else fails the run.
const globToRegExp = (glob) => {
  if (/[[\]{}!()+@]/.test(glob)) throw new Error(`unsupported glob syntax: ${glob}`);
  const re = glob.replace(/\*\*\/|\*\*|\*|\?|[.^$|\\]/g, (m) =>
    m === "**/" ? "(?:.*/)?" : m === "**" ? ".*" : m === "*" ? "[^/]*" : m === "?" ? "[^/]" : `\\${m}`
  );
  return new RegExp(`^${re}$`, "s");
};

// Supports the subset of the actions/labeler format that .github/labeler.yml uses:
//   "<label>": [{ changed-files: [{ any-glob-to-any-file: [<glob>, ...] }] }]
const parseGlobs = (label, entries) => {
  const globs = entries.flatMap((entry) => {
    const keys = Object.keys(entry);
    if (keys.length !== 1 || keys[0] !== "changed-files") {
      throw new Error(`${label}: unsupported rule ${keys.join(", ") || "(empty)"}`);
    }
    return entry["changed-files"].flatMap((matcher) => {
      const kinds = Object.keys(matcher);
      if (kinds.length !== 1 || kinds[0] !== "any-glob-to-any-file") {
        throw new Error(`${label}: unsupported matcher ${kinds.join(", ") || "(empty)"}`);
      }
      return [].concat(matcher["any-glob-to-any-file"]).map(globToRegExp);
    });
  });
  if (!globs.length) throw new Error(`${label}: empty rule`);
  return globs;
};

const withRetry = async (fn, { maxAttempts = 4, baseDelayMs = 1000, core, sleep } = {}) => {
  const wait = sleep || ((ms) => new Promise((resolve) => setTimeout(resolve, ms)));
  for (let attempt = 1; ; attempt++) {
    try {
      return await fn();
    } catch (err) {
      const is5xx = err && typeof err.status === "number" && err.status >= 500 && err.status < 600;
      if (!is5xx || attempt >= maxAttempts) throw err;
      const delayMs = baseDelayMs * 2 ** (attempt - 1);
      core.warning(`GitHub API ${err.status}; retrying in ${delayMs}ms (attempt ${attempt}/${maxAttempts})`);
      await wait(delayMs);
    }
  }
};

const sync = async ({ github, context, core, configPath = `${process.env.RUNNER_TEMP}/labeler.json`, sleep }) => {
  const config = JSON.parse(fs.readFileSync(configPath, "utf8"));
  const rules = new Map(Object.entries(config).map(([label, entries]) => [label, parseGlobs(label, entries)]));
  const retry = (fn) => withRetry(fn, { core, sleep });

  const pull = { owner: context.repo.owner, repo: context.repo.repo };
  const number = context.payload.pull_request.number;
  const files = (
    await retry(() => github.paginate(github.rest.pulls.listFiles, { ...pull, pull_number: number, per_page: 100 }))
  ).map((f) => f.filename);
  // The API lists at most 3000 files. Past that, a label whose files are not listed would look
  // unmatched, so labels are only added, never removed.
  const filesCapped = files.length >= 3000;

  const current = new Set(
    (
      await retry(() =>
        github.paginate(github.rest.issues.listLabelsOnIssue, { ...pull, issue_number: number, per_page: 100 })
      )
    ).map((l) => l.name)
  );
  const matching = new Set(
    [...rules].filter(([, globs]) => files.some((f) => globs.some((g) => g.test(f)))).map(([label]) => label)
  );
  const toRemove = filesCapped ? [] : [...current].filter((l) => rules.has(l) && !matching.has(l));
  const remaining = Math.max(0, 100 - (current.size - toRemove.length));
  const missing = [...matching].filter((l) => !current.has(l));
  const toAdd = missing.slice(0, remaining);
  if (missing.length > toAdd.length) {
    core.warning(`PR label limit (100) reached; skipped: ${missing.slice(remaining).join(", ")}`);
  }

  core.info(
    `${files.length} changed files${filesCapped ? " (API limit reached; not removing labels)" : ""}; matching: ${[...matching].join(", ") || "none"}`
  );
  const removed = [];
  for (const name of toRemove) {
    try {
      await retry(() => github.rest.issues.removeLabel({ ...pull, issue_number: number, name }));
      removed.push(name);
    } catch (err) {
      if (err.status !== 404) throw err;
    }
  }
  if (toAdd.length) {
    await retry(() => github.rest.issues.addLabels({ ...pull, issue_number: number, labels: toAdd }));
  }
  core.info(`added: ${toAdd.join(", ") || "none"}; removed: ${removed.join(", ") || "none"}`);
};

module.exports = { sync, globToRegExp, parseGlobs, withRetry };
