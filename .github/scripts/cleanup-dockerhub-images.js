const repository = "https://hub.docker.com/v2/repositories/timberio/vector/tags/";
const nightly = /^nightly-\d{4}-\d{2}-\d{2}-.+$/;
const retentionMs = 14 * 24 * 60 * 60 * 1000;

module.exports = async function cleanup({
  username,
  password,
  dryRun = true,
  fetchImpl = fetch,
  now = Date.now(),
  log = console.log
}) {
  if (!username || !password) {
    throw new Error("Docker Hub username and password are required");
  }

  const login = await fetchImpl("https://hub.docker.com/v2/users/login/", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ username, password }),
    redirect: "error",
    signal: AbortSignal.timeout(30_000)
  });
  if (!login.ok) {
    throw new Error(`Docker Hub login failed: HTTP ${login.status}`);
  }
  const { token } = await login.json();
  if (typeof token !== "string" || !token) {
    throw new Error("Docker Hub login did not return a token");
  }

  async function request(url, method = "GET") {
    if (!url.startsWith(repository)) {
      throw new Error("Unexpected Docker Hub pagination URL");
    }
    const response = await fetchImpl(url, {
      method,
      headers: { Authorization: `JWT ${token}` },
      redirect: "error",
      signal: AbortSignal.timeout(30_000)
    });
    if (!response.ok && response.status !== 404) {
      throw new Error(`Docker Hub ${method} failed: HTTP ${response.status}`);
    }
    return response;
  }

  function eligible(tag) {
    const updated = Date.parse(tag.last_updated);
    return nightly.test(tag.name) && updated < now - retentionMs;
  }

  // Finish pagination before deleting anything: deletions shift page offsets.
  const candidates = new Map();
  const visited = new Set();
  let url = `${repository}?page_size=100`;
  while (url) {
    if (visited.has(url)) {
      throw new Error("Docker Hub pagination repeated a page");
    }
    visited.add(url);
    const response = await request(url);
    if (!response.ok) {
      throw new Error(`Docker Hub listing failed: HTTP ${response.status}`);
    }
    const page = await response.json();
    if (!Array.isArray(page.results)) {
      throw new Error("Docker Hub listing did not contain tags");
    }
    for (const tag of page.results) {
      if (eligible(tag)) candidates.set(tag.name, tag);
    }
    url = page.next;
  }

  const result = { candidates: candidates.size, deleted: 0, skipped: 0 };
  log(`${dryRun ? "Previewing" : "Deleting"} ${candidates.size} Docker Hub nightly tags older than 14 days`);
  for (const tag of candidates.values()) {
    if (dryRun) {
      log(`[dry-run] ${tag.name} (last updated ${tag.last_updated})`);
      continue;
    }
    const tagUrl = `${repository}${encodeURIComponent(tag.name)}/`;
    const response = await request(tagUrl);
    const current = response.ok ? await response.json() : null;
    if (
      !current ||
      current.name !== tag.name ||
      !eligible(current) ||
      current.last_updated !== tag.last_updated ||
      current.digest !== tag.digest
    ) {
      log(`Skipping changed or missing tag: ${tag.name}`);
      result.skipped += 1;
      continue;
    }
    const deleted = await request(tagUrl, "DELETE");
    if (deleted.status !== 204 && deleted.status !== 404) {
      throw new Error(`Docker Hub deletion failed: HTTP ${deleted.status}`);
    }
    if (deleted.status === 404) {
      log(`Skipping missing tag: ${tag.name}`);
      result.skipped += 1;
      continue;
    }
    log(`Deleted ${tag.name}`);
    result.deleted += 1;
  }
  return result;
};
