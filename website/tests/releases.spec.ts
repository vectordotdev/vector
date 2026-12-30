import { test, expect } from "./fixtures";

for (const version of ["0.58.0", "0.59.0", "0.60.0", "0.61.0", "0.63.0"]) {
  test(`generated description fills the listing and release page for ${version}`, async ({ page }) => {
    await page.goto("/releases/");
    const card = page.locator(`a[href="/releases/${version}/"]`).filter({ hasText: `Version ${version}` });
    const listing = card.locator("xpath=following-sibling::div[1]").locator(".release-description");
    await expect(listing).toContainText(`is happy to announce Vector ${version}!`);
    await expect(listing).toContainText(/Thanks to the \d+ contributors who made the \d+ changes/);
    await expect(listing.getByRole("link", { name: "upgrade guide", exact: true })).toBeVisible();
    await listing.getByRole("link", { name: "View the full release notes" }).click();
    await expect(page).toHaveURL(`/releases/${version}/`);

    const description = page.locator(".release-description");
    await expect(description).toContainText(`is happy to announce Vector ${version}!`);
    await expect(description.getByRole("link", { name: "View the full release notes" })).toHaveCount(0);
    for (const link of await description.locator("li a").all()) {
      const label = await link.innerText();
      const href = (await link.getAttribute("href"))!;
      const anchor = new URL(href, page.url()).hash;
      await expect(page.locator(anchor)).toHaveText(label);
    }
    await description.getByRole("link", { name: "upgrade guide", exact: true }).click();
    await expect(
      page
        .locator("h1, h2")
        .filter({ hasText: /Upgrade Guide/i })
        .first()
    ).toBeVisible();
  });
}

test("handwritten release descriptions retain their content", async ({ page }) => {
  for (const path of ["/releases/", "/releases/0.57.0/"]) {
    await page.goto(path);
    const description = page.locator(".release-description").filter({ hasText: "over-restrict now and relax later" });
    await expect(description).toContainText("Breaking Changes");
    await expect(description).not.toContainText("is happy to announce Vector");
    await expect(description).toContainText("environment variable interpolation is now disabled by default");
  }
});

for (const width of [1280, 390]) {
  test(`VRL migration links to its upgrade-guide card at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.goto("/releases/0.61.0/#vrl-fixes");
    const changelog = page.locator(".vrl-changelog");
    const entry = changelog.locator(".vrl-changelog-entry").filter({
      has: page.locator('a[href="https://github.com/vectordotdev/vrl/pull/2001"]')
    });

    await expect(changelog.locator(".vrl-changelog-entry")).toHaveCount(6);
    await expect(entry).toContainText("the compiler previously rejected error handling for this call as unnecessary");
    await expect(entry.locator("pre")).toHaveCount(0);
    await entry.getByRole("link", { name: "upgrade guide", exact: true }).click();
    await expect(page).toHaveURL(/#vrl-to-unix-timestamp-nanoseconds$/);
    const migration = page.locator(".upgrade-guide-entry").filter({
      has: page.locator("#vrl-to-unix-timestamp-nanoseconds")
    });
    await expect(migration).toContainText("they no longer compile until the error is handled");
    await expect(migration.locator("pre")).toHaveText([
      'to_unix_timestamp(ts, unit: "nanoseconds")',
      'to_unix_timestamp!(ts, unit: "nanoseconds")',
      'to_unix_timestamp(ts, unit: "nanoseconds") ?? 0'
    ]);
    await expect(entry.getByRole("link", { name: "suryakant-source", exact: true })).toBeVisible();

    await expect(migration.getByRole("link", { name: "suryakant-source", exact: true })).toBeVisible();
    const card = (await migration.boundingBox())!;
    expect(card.x).toBeGreaterThanOrEqual(0);
    expect(card.x + card.width).toBeLessThanOrEqual(width);
    for (const block of await migration.locator("pre, p").all()) {
      const box = (await block.boundingBox())!;
      expect(box.x).toBeGreaterThan(card.x);
      expect(box.x + box.width).toBeLessThan(card.x + card.width);
      expect(box.y + box.height).toBeLessThan(card.y + card.height);
    }
    await expect(migration).toHaveCSS("border-top-width", "1px");
    await expect(migration).toHaveCSS("border-bottom-width", "1px");
    const background = await migration.evaluate((element) => getComputedStyle(element).backgroundColor);
    await page.getByRole("button", { name: "Toggle dark mode" }).click();
    await expect(migration).not.toHaveCSS("background-color", background);
  });
}

test("0.59 VRL changelog links to the inline migration", async ({ page }) => {
  await page.goto("/releases/0.59.0/");
  const changelog = page.locator(".vrl-changelog");
  const attribution = page.getByRole("link", { name: "#1861", exact: true });
  const entry = changelog.locator(".vrl-changelog-entry").filter({ has: attribution });
  await expect(changelog.locator(".vrl-changelog-entry")).toHaveCount(8);
  await expect(entry.locator("pre")).toHaveCount(0);

  const enhancements = changelog.locator("#vrl-enhancements + ul");
  await expect(enhancements.getByRole("link", { name: "#1953", exact: true })).toBeVisible();

  await entry.getByRole("link", { name: "upgrade guide", exact: true }).click();
  await expect(page).toHaveURL("/releases/0.59.0/#vrl-array-element-type-constraints");
  const guide = page.locator(".upgrade-guide");
  await expect(guide.locator(".upgrade-guide-entry")).toHaveCount(7);
  const migration = guide.locator(".upgrade-guide-entry").filter({ has: attribution });
  await expect(migration.locator("pre")).toHaveText([
    'join!(["sources", "transforms", "sinks"], separator: ", ")',
    'join(["sources", "transforms", "sinks"], separator: ", ")'
  ]);
});

for (const { version, oldGuide, cards, migration, subheading } of [
  {
    version: "0.55.0",
    oldGuide: "/highlights/2026-04-20-0-55-0-upgrade-guide/",
    cards: 4,
    migration: "http-headers-removed",
    subheading: "action-needed-2"
  },
  {
    version: "0.57.0",
    oldGuide: "/highlights/2026-07-14-0-57-0-upgrade-guide/",
    cards: 3,
    migration: "template-confinement",
    subheading: "action-needed-file-sink"
  },
  {
    version: "0.58.0",
    oldGuide: "/highlights/2026-08-26-0-58-0-upgrade-guide/",
    cards: 7,
    migration: "webhdfs-sink-defaults-endpoints-to-https",
    subheading: "old-silently-dropped-events"
  },
  {
    version: "0.59.0",
    oldGuide: "/highlights/2026-10-05-0-59-0-upgrade-guide/",
    cards: 7,
    migration: "avro-strict-schema-parsing",
    subheading: "array"
  },
  {
    version: "0.60.0",
    oldGuide: "/highlights/2026-10-19-0-60-0-upgrade-guide/",
    cards: 2,
    migration: "influxdb-version-required",
    subheading: "new"
  }
]) {
  test("legacy upgrade guide links keep their destinations for " + version, async ({ page }) => {
    const release = "/releases/" + version + "/";
    await page.goto(oldGuide);
    await expect(page).toHaveURL(release + "#upgrade-guide");
    await expect(page.locator(".upgrade-guide-entry")).toHaveCount(cards);

    for (const [fragment, target] of [
      [migration, migration],
      [subheading, "upgrade-guide-" + subheading]
    ]) {
      await page.goto(oldGuide + "#" + fragment);
      await expect(page).toHaveURL(release + "#" + target);
      await expect(page.locator("#" + target)).toBeInViewport();
    }
  });
}

for (const { version, pulls } of [
  { version: "0.56.0", pulls: [1773, 1775] },
  { version: "0.57.0", pulls: [1811, 1784, 1798] },
  { version: "0.59.0", pulls: [1930, 1932, 1961, 1951] },
  { version: "0.60.0", pulls: [1987, 1984] },
  { version: "0.61.0", pulls: [2002] },
  { version: "0.63.0", pulls: [2044] }
]) {
  test("VRL performance improvements match upstream for " + version, async ({ page }) => {
    await page.goto("/releases/" + version + "/#vrl-performance-improvements");
    const changelog = page.locator(".vrl-changelog");
    await expect(changelog.locator("#vrl-performance-improvements")).toBeInViewport();
    const entries = changelog.locator(
      "#vrl-performance-improvements ~ ul:not(#vrl-performance-improvements ~ h4 ~ ul)"
    );
    await expect(entries.locator(".vrl-changelog-entry")).toHaveCount(pulls.length);
    const links = await entries
      .locator('a[href*="/pull/"]')
      .evaluateAll((links) => links.map((link) => link.getAttribute("href")));
    expect(links).toEqual(pulls.map((pr) => "https://github.com/vectordotdev/vrl/pull/" + pr));
  });
}

test("former VRL enhancements links land on the performance section", async ({ page }) => {
  for (const version of ["0.57.0", "0.60.0"]) {
    await page.goto("/releases/" + version + "/#vrl-enhancements");
    await expect(page.locator("#vrl-enhancements")).toHaveCount(1);
    await expect(page.locator("#vrl-performance-improvements")).toBeInViewport();
  }
});

test("older VRL changelogs retain their attribution formats", async ({ page }) => {
  await page.goto("/releases/0.56.0/");
  await expect(page.locator(".vrl-changelog-entry")).toHaveCount(14);
  await expect(page.locator('.vrl-changelog-entry del a[href$="/pull/1774"]')).toBeVisible();
  await expect(page.locator("#vrl-fixes")).toHaveCount(1);
  await expect(page.locator("#vrl-fixes-1")).toHaveCount(1);

  await page.goto("/releases/0.55.0/");
  const legacy = page.locator(".vrl-changelog");
  await expect(legacy).toContainText("encode_csv");
  await expect(legacy).toContainText("authors: armleth");
  await expect(legacy.locator('a[href="https://github.com/vectordotdev/vrl/pull/1649"]')).toBeVisible();
});

test("inline guide subheadings have scoped links", async ({ page }) => {
  await page.goto("/releases/0.61.0/");
  const guide = page.locator(".upgrade-guide");
  await expect(guide.locator("#vector-sink-default-https")).toBeVisible();
  const headings = await guide.locator("h4, h5, h6").evaluateAll((elements) => elements.map((element) => element.id));
  expect(headings.length).toBeGreaterThan(0);
  expect(headings.every((id) => id.startsWith("upgrade-guide-"))).toBe(true);

  const old = guide.locator("#upgrade-guide-old");
  await expect(old.locator('a[href="#upgrade-guide-old"]')).toHaveCount(2);
  const tocLink = page.locator('#toc a[href="#upgrade-guide-old"]');
  await tocLink.click();
  await expect(page).toHaveURL(/#upgrade-guide-old$/);
  await expect(old).toBeInViewport();
});

for (const { version, count, description } of [
  { version: "0.9.0", count: 5, description: "Lift the internal thread limit to enable full concurrency" },
  { version: "0.14.0", count: 1, description: "Improve disk buffer compaction performance" },
  { version: "0.47.0", count: 2, description: "Zlib compression and decompression are now more efficient" },
  { version: "0.60.0", count: 2, description: "Share the default log schema definition across new events" },
  { version: "0.61.0", count: 3, description: "Avoid storing a copy of the default schema definition on every event" },
  { version: "0.63.0", count: 2, description: "Concurrent transforms now reuse their definitions across batches" }
]) {
  test(`performance improvements have a stable section for ${version}`, async ({ page }) => {
    await page.goto(`/releases/${version}/#performance-improvements`);
    const heading = page.locator("#performance-improvements");
    await expect(heading).toHaveCount(1);
    await expect(heading).toHaveText(`${count} performance improvement${count === 1 ? "" : "s"}`);
    await expect(heading.locator("../..")).toContainText(description);
  });
}
