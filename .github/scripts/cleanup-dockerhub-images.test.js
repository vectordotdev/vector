const assert = require("node:assert/strict");
const test = require("node:test");
const cleanup = require("./cleanup-dockerhub-images.js");

const repository = "https://hub.docker.com/v2/repositories/timberio/vector/tags/";
const old = { name: "nightly-2026-11-01-alpine", last_updated: "2026-11-01T00:00:00Z", digest: "sha256:old" };
const now = Date.parse("2026-12-09T00:00:00Z");

function fixture(responses, options = {}) {
  const requests = [];
  return {
    requests,
    run: () =>
      cleanup({
        username: "test-user",
        password: "test-password",
        now,
        log: () => {},
        ...options,
        fetchImpl: async (url, init) => {
          requests.push({ url, ...init });
          const response = responses.shift();
          assert.ok(response, `Unexpected request: ${init.method} ${url}`);
          return new Response(response.status === 204 ? null : JSON.stringify(response.body), {
            status: response.status ?? 200
          });
        }
      })
  };
}

test("dry run preserves releases, floating aliases, recent and invalid timestamps", async () => {
  const f = fixture([
    { body: { token: "test-token" } },
    {
      body: {
        next: null,
        results: [
          old,
          { ...old, name: "0.63.0-alpine" },
          { ...old, name: "nightly-alpine" },
          { ...old, name: "nightly" },
          { ...old, name: "nightly-2026-12-08-alpine", last_updated: "2026-12-08T00:00:00Z" },
          { ...old, name: "nightly-2026-11-25-alpine", last_updated: "2026-11-25T00:00:00Z" },
          { ...old, name: "nightly-2026-11-02-alpine", last_updated: "invalid" }
        ]
      }
    }
  ]);
  assert.deepEqual(await f.run(), { candidates: 1, deleted: 0, skipped: 0 });
  assert.deepEqual(
    f.requests.map((r) => r.method),
    ["POST", "GET"]
  );
  assert.equal(f.requests[1].headers.Authorization, "JWT test-token");
});

test("collects every page before deleting and rechecks selected tags", async () => {
  const next = `${repository}?page_size=100&page=2`;
  const second = { ...old, name: "nightly-2026-11-02-debian" };
  const f = fixture(
    [
      { body: { token: "test-token" } },
      { body: { next, results: [old] } },
      { body: { next: null, results: [second] } },
      { body: old },
      { status: 204 },
      { body: second },
      { status: 204 }
    ],
    { dryRun: false }
  );
  assert.deepEqual(await f.run(), { candidates: 2, deleted: 2, skipped: 0 });
  assert.deepEqual(
    f.requests.map((r) => r.method),
    ["POST", "GET", "GET", "GET", "DELETE", "GET", "DELETE"]
  );
  assert.equal(f.requests[2].url, next);
  assert.equal(f.requests[4].url, `${repository}${old.name}/`);
});

test("does not delete a tag that was republished after listing", async () => {
  const f = fixture(
    [
      { body: { token: "test-token" } },
      { body: { next: null, results: [old] } },
      { body: { ...old, last_updated: "2026-12-09T00:00:00Z", digest: "sha256:new" } }
    ],
    { dryRun: false }
  );
  assert.deepEqual(await f.run(), { candidates: 1, deleted: 0, skipped: 1 });
  assert.ok(f.requests.every((r) => r.method !== "DELETE"));
});

test("rejects off-repository pagination before sending credentials", async () => {
  const f = fixture(
    [{ body: { token: "test-token" } }, { body: { next: "https://example.com/steal", results: [old] } }],
    { dryRun: false }
  );
  await assert.rejects(f.run(), /Unexpected Docker Hub pagination URL/);
  assert.equal(f.requests.length, 2);
});

test("a listing failure prevents all deletions", async () => {
  const f = fixture(
    [{ body: { token: "test-token" } }, { body: { next: `${repository}?page=2`, results: [old] } }, { status: 429 }],
    { dryRun: false }
  );
  await assert.rejects(f.run(), /HTTP 429/);
  assert.ok(f.requests.every((r) => r.method !== "DELETE"));
});

test("reports deletion failures without exposing response bodies or credentials", async () => {
  const f = fixture(
    [
      { body: { token: "test-token" } },
      { body: { next: null, results: [old] } },
      { body: old },
      { status: 403, body: { error: "test-password" } }
    ],
    { dryRun: false }
  );
  await assert.rejects(f.run(), { message: "Docker Hub DELETE failed: HTTP 403" });
});

test("authentication failure stops before listing and does not expose the response", async () => {
  const f = fixture([{ status: 401, body: { error: "test-password" } }]);
  await assert.rejects(f.run(), { message: "Docker Hub login failed: HTTP 401" });
  assert.equal(f.requests.length, 1);
});

test("missing tags are skipped when rechecking or deleting", async () => {
  const second = { ...old, name: "nightly-2026-11-02-debian" };
  const f = fixture(
    [
      { body: { token: "test-token" } },
      { body: { next: null, results: [old, second] } },
      { status: 404 },
      { body: second },
      { status: 404 }
    ],
    { dryRun: false }
  );
  assert.deepEqual(await f.run(), { candidates: 2, deleted: 0, skipped: 2 });
});
