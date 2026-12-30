import type { Page } from "@playwright/test";
import { test, expect } from "./fixtures";

const quickstart = "/docs/setup/quickstart/";
const remap = "/docs/reference/configuration/transforms/remap/";

test("homepage renders the React globe and diagram and links to VRL", async ({ page }) => {
  await page.goto("/");
  await expect(
    page.getByRole("heading", { name: "Take control of your observability data", exact: true })
  ).toBeVisible();
  await expect(page.locator("#globe svg")).toBeVisible();
  await expect(page.locator("#diagram svg")).toBeVisible();
  await page.locator('#diagram a[href="/docs/reference/vrl"]').click();
  await expect(page).toHaveURL(/\/docs\/reference\/vrl\/?$/);
  await expect(page.getByRole("heading", { level: 1 })).toContainText("Vector Remap Language");
});

async function withScriptDelayed(page: Page, url: string, script: string, check: () => Promise<void>) {
  let releaseApp!: () => void;
  const appReady = new Promise<void>((resolve) => {
    releaseApp = resolve;
  });
  await page.route(script, async (route) => {
    await appReady;
    await route.continue();
  });

  try {
    await page.goto(url, { waitUntil: "commit" });
    await check();
    expect(await page.evaluate(() => document.readyState)).not.toBe("complete");
  } finally {
    releaseApp();
  }
  await page.waitForLoadState();
}

test("the homepage is visible in the system theme before Alpine loads", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: "dark" });

  await withScriptDelayed(page, "/", "**/js/app.*.js", async () => {
    await expect(page.locator("html")).toHaveClass(/\bdark\b/);
    await expect(page.getByRole("heading", { name: "Take control of your observability data" })).toBeVisible();
    await expect(page.locator("#mobile-menu")).toBeHidden();
  });
});

test("Quickstart choices precede their panels and work before Alpine loads", async ({ page }) => {
  const tabs = page.locator(".tabs").first();
  const script = tabs.locator(".tabs-panel").filter({ hasText: "sh.vector.dev" });
  const docker = tabs.locator(".tabs-panel").filter({ hasText: "docker pull" });

  await withScriptDelayed(page, quickstart, "**/js/app.*.js", async () => {
    await expect(script).toBeVisible();
    await expect(docker).toBeAttached();
    await expect(docker).toBeHidden();
    // The visible panel follows all choices in the document and accessibility trees.
    const choices = tabs.getByRole("radio");
    await expect(choices).toHaveCount(2);
    const panelId = await script.getAttribute("id");
    expect(
      await choices.evaluateAll((radios, id) => {
        const panel = document.getElementById(id!);
        return (
          !!panel && radios.every((radio) => radio.compareDocumentPosition(panel) & Node.DOCUMENT_POSITION_FOLLOWING)
        );
      }, panelId)
    ).toBe(true);

    const defaultTab = tabs.getByRole("radio", { name: "Script", exact: true });
    await defaultTab.focus();
    await defaultTab.press("ArrowRight");
    await expect(docker).toBeVisible();
    await expect(script).toBeHidden();
  });
});

test.describe("with JavaScript disabled", () => {
  test.use({ javaScriptEnabled: false });

  test("troubleshooting tabs expose platform instructions", async ({ page }) => {
    await page.goto("/guides/level-up/troubleshooting/");
    const tabs = page.locator(".tabs").first();
    await expect(tabs.getByRole("radio", { name: "Manual", exact: true })).toBeChecked();
    await tabs.getByText("Systemd", { exact: true }).click();
    await expect(tabs.locator(".tabs-panel:visible")).toContainText("journalctl");
    await tabs.getByText("Homebrew", { exact: true }).click();
    await expect(tabs.locator(".tabs-panel:visible")).toContainText("tail -f /usr/local/var/log/vector.log");
  });
});

for (const viewport of [
  { width: 390, height: 844 },
  { width: 1440, height: 900 }
]) {
  test(`homepage graphics reserve their height and center the diagram at ${viewport.width}px`, async ({ page }) => {
    await page.setViewportSize(viewport);
    const graphics = page.locator("#diagram, #globe");
    const heights = () =>
      graphics.evaluateAll((elements) => elements.map((element) => element.getBoundingClientRect().height));

    const diagramOffset = () =>
      page.locator("#diagram").evaluate((element) => {
        const diagram = element.getBoundingClientRect();
        const section = element.parentElement!.getBoundingClientRect();
        return Math.abs(diagram.left + diagram.width / 2 - (section.left + section.width / 2));
      });

    let initialHeights: number[] = [];
    await withScriptDelayed(page, "/", "**/js/home.*.js", async () => {
      await expect(graphics).toHaveCount(2);
      await expect.poll(heights).toEqual([expect.any(Number), 750]);
      initialHeights = await heights();
      expect(initialHeights[0]).toBeGreaterThan(0);
      expect(await diagramOffset()).toBeLessThan(1);
    });
    await expect(graphics.locator("svg")).toHaveCount(2);
    expect(await heights()).toEqual(initialHeights);
    expect(await diagramOffset()).toBeLessThan(1);
  });
}

test("homepage graphics collapse if their script fails", async ({ page }) => {
  const diagram = page.locator("#diagram");
  const globe = page.locator("#globe");

  await withScriptDelayed(page, "/", "**/js/home.*.js", async () => {
    await expect(diagram).toBeVisible();
    await expect.poll(() => globe.evaluate((element) => element.getBoundingClientRect().height)).toBe(750);

    // Exercise the script's error handler without sending a failing request through the shared fixture.
    await page.locator('script[src*="/js/home."]').dispatchEvent("error");
    await expect(diagram).toHaveCSS("display", "none");
    await expect(globe).toHaveCSS("display", "none");
  });
});

test("component docs show only the default configuration before Alpine loads", async ({ page }) => {
  const content = page.getByRole("main", { name: "Main documentation content" });
  const configs = content.locator("div[x-data]").filter({
    has: page.getByRole("heading", { name: "Example configurations", exact: true })
  });
  const collapsedExamples = content.locator('div[x-data="{ open: false }"] > div[x-show="open"]');

  await withScriptDelayed(page, remap, "**/js/app.*.js", async () => {
    await expect(configs.locator("pre")).toHaveCount(6);
    await expect(configs.locator("pre:visible")).toHaveCount(1);
    await expect(configs.locator("pre:visible code")).toHaveAttribute("data-lang", "yaml");
    await expect(collapsedExamples.first()).toBeAttached();
    await expect(collapsedExamples.and(page.locator(":visible"))).toHaveCount(0);
  });

  await configs.getByRole("button", { name: "Advanced", exact: true }).click();
  await configs.getByRole("button", { name: "JSON", exact: true }).click();
  await expect(configs.locator("pre:visible")).toHaveCount(1);
  await expect(configs.locator("pre:visible")).toContainText('"type": "remap"');

  const fieldExample = collapsedExamples.first();
  await fieldExample.locator("..").locator("a.cursor-pointer").click();
  await expect(fieldExample).toBeVisible();
});

test("the homepage globe moves only in view while motion is allowed", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/");
  const globe = page.locator("#globe");
  const marker = globe.locator("circle.marker").first();
  const position = () => marker.getAttribute("cx");
  const remainsStill = () =>
    marker.evaluate(
      (element) =>
        new Promise<boolean>((resolve) => {
          const observer = new MutationObserver(() => {
            clearTimeout(timeout);
            observer.disconnect();
            resolve(false);
          });
          const timeout = setTimeout(() => {
            observer.disconnect();
            resolve(true);
          }, 150);
          observer.observe(element, { attributes: true, attributeFilter: ["cx"] });
        })
    );

  await expect(globe).toHaveAttribute("data-dd-excluded-activity-mutations", "");
  await globe.scrollIntoViewIfNeeded();
  expect(await remainsStill()).toBe(true);
  const stillPosition = await position();

  await page.emulateMedia({ reducedMotion: "no-preference" });
  await expect.poll(position).not.toBe(stillPosition);

  await page.evaluate(() => window.scrollTo({ top: 0, behavior: "instant" }));
  await expect(globe).not.toBeInViewport();
  await expect.poll(remainsStill).toBe(true);

  const pausedPosition = await position();
  await globe.scrollIntoViewIfNeeded();
  await expect.poll(position).not.toBe(pausedPosition);
});

test("theme changes the rendered colors and persists across reloads and pages", async ({ page }) => {
  await page.goto(quickstart);
  const body = page.locator("body");
  const toggle = page.getByRole("button", { name: "Toggle dark mode" });
  await expect(toggle).toBeVisible();
  const lightBackground = await body.evaluate((element) => getComputedStyle(element).backgroundColor);

  await toggle.click();
  await expect(body).not.toHaveCSS("background-color", lightBackground);
  const darkBackground = await body.evaluate((element) => getComputedStyle(element).backgroundColor);
  await page.reload();
  await expect(body).toHaveCSS("background-color", darkBackground);
  await page.goto(remap);
  await expect(body).toHaveCSS("background-color", darkBackground);
  await toggle.click();
  await expect(body).toHaveCSS("background-color", lightBackground);
});

test("documentation TOC navigates to a visible section", async ({ page }) => {
  await page.goto(quickstart);
  await page
    .getByRole("complementary", { name: "Table of contents" })
    .getByRole("link", { name: "Configure Vector", exact: true })
    .click();
  await expect(page).toHaveURL(/#configure-vector$/);
  await expect(page.getByRole("heading", { name: "Configure Vector", exact: true })).toBeInViewport();
});

test("exact component search supports keyboard navigation", async ({ page }) => {
  await page.goto(quickstart);
  await page.locator("#site-search").getByRole("button", { name: "Search", exact: false }).click();
  const search = page.getByRole("searchbox");
  await search.fill("remap transform");
  const options = page.locator(".aa-Panel").getByRole("option");
  await expect(options.nth(1)).toBeVisible();
  await expect(options.first().getByRole("link")).toHaveAttribute("href", remap);
  await expect(options.first()).toHaveAttribute("aria-selected", "true");
  await search.press("ArrowDown");
  await expect(options.nth(1)).toHaveAttribute("aria-selected", "true");
  await search.press("ArrowUp");
  await expect(options.first()).toHaveAttribute("aria-selected", "true");
  await search.press("Enter");
  await expect(page).toHaveURL(new RegExp(`${remap}$`));
  await expect(page.getByRole("heading", { level: 1 })).toContainText("Remap");
});

test("VRL search accepts function prefixes and navigates to the function", async ({ page, browserName }) => {
  if (browserName === "firefox") {
    // Reproduce Firefox scrolling to the fragment before DOM-ready controls change its position.
    await page.addInitScript(() => {
      document.addEventListener("DOMContentLoaded", () => document.querySelector(":target")?.scrollIntoView(), {
        capture: true
      });
      window.addEventListener("DOMContentLoaded", () => {
        const target = document.querySelector(":target");
        if (!target) return;
        const rect = target.getBoundingClientRect();
        sessionStorage.setItem("fragment-in-view-after-init", String(rect.top < innerHeight && rect.bottom > 0));
      });
    });
  }
  await page.goto(quickstart);
  await page.locator("#site-search").getByRole("button", { name: "Search", exact: false }).click();
  await page.getByRole("searchbox").fill("parse_jso");
  const result = page.locator(".aa-Panel").getByRole("link").filter({ hasText: "parse_json" }).first();
  await expect(result).toHaveAttribute("href", "/docs/reference/vrl/functions/#parse_json");
  await result.click();
  // The click resolves at commit; WebKit on CI can still be parsing this large page, so wait for load.
  await page.waitForURL(/\/docs\/reference\/vrl\/functions\/#parse_json$/);
  if (browserName === "firefox") {
    expect(await page.evaluate(() => sessionStorage.getItem("fragment-in-view-after-init"))).toBe("true");
  }
  await expect(page.getByRole("heading", { name: "parse_json", exact: true })).toBeInViewport();
});

test("Pagefind returns full-text results and handles an unmatched query", async ({ page }) => {
  await page.goto(quickstart);
  await page.locator("#site-search").getByRole("button", { name: "Search", exact: false }).click();
  const search = page.getByRole("searchbox");
  await search.fill("backpressure");
  const result = page.locator(".aa-Panel").getByRole("link").first();
  await expect(result).toContainText(/backpressure/i);
  const href = await result.getAttribute("href");
  await result.click();
  await expect(page).toHaveURL(new URL(href!, page.url()).href);
  await page.locator("#site-search").getByRole("button", { name: "Search", exact: false }).click();
  await search.fill('"zzzxqvunmatchedquery"');
  await expect(page.getByText(/no results found/i)).toBeVisible();
  await search.press("Escape");
  await expect(page.locator(".aa-Panel")).toBeHidden();
});

async function checkSidebarNavigation(page: Page, dismissWith: "button" | "Escape") {
  const sidebarToggle = page.getByText("Sidebar", { exact: true });
  const sidebar = page.getByRole("dialog").filter({
    has: page.getByRole("button", { name: "Close docs slideover panel" })
  });
  await sidebarToggle.click();
  await expect(sidebar).toBeVisible();
  await expect(sidebarToggle).toBeHidden();
  if (dismissWith === "Escape") {
    await page.keyboard.press("Escape");
  } else {
    await sidebar.getByRole("button", { name: "Close docs slideover panel" }).click();
  }
  await expect(sidebar).toBeHidden();
  await expect(sidebarToggle).toBeVisible();
  await sidebarToggle.click();
  await sidebar.getByRole("link", { name: "Vector Remap Language", exact: true }).click();
  await expect(page).toHaveURL(/\/docs\/reference\/vrl\/?$/);
}

test("mobile navigation opens, navigates, and closes the docs sidebar", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/");
  const menu = page.locator("#mobile-menu");
  await expect(menu).toBeHidden();
  await page.getByRole("button", { name: "Open navbar dropdown menu" }).click();
  await expect(menu).toBeVisible();
  await menu.getByRole("link", { name: "Docs", exact: true }).click();
  await expect(page).toHaveURL(/\/docs\/?$/);
  await checkSidebarNavigation(page, "button");
});

test("mobile component sidebar opens, closes, and navigates", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/docs/reference/configuration/sinks/amqp/");
  await checkSidebarNavigation(page, "Escape");
});

test("mobile Updates modal covers the sidebar control and dismisses from the bottom backdrop", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/docs/");
  const sidebarToggle = page.getByText("Sidebar", { exact: true });
  const sidebarControl = (await sidebarToggle.boundingBox())!;
  const sidebar = page.getByRole("dialog").filter({
    has: page.getByRole("button", { name: "Close docs slideover panel" })
  });
  const modal = page.locator('[id="12461"]');
  await page.getByRole("button", { name: "Open navbar dropdown menu" }).click();
  await page.locator("#mobile-menu").getByRole("button", { name: "Updates", exact: true }).click();
  await expect(modal).toBeVisible();

  // Tap the backdrop at the underlying Sidebar control, not the modal close button.
  await page.mouse.click(sidebarControl.x + sidebarControl.width / 2, sidebarControl.y + sidebarControl.height / 2);
  await expect(modal).toBeHidden();
  await expect(sidebar).toBeHidden();
  await sidebarToggle.click();
  await expect(sidebar).toBeVisible();
});

test("content headings are keyboard-focusable and navbar has no tabindex", async ({ page }) => {
  await page.goto(quickstart);
  const navbar = page.locator("nav:has(#site-search)");
  await expect(navbar).not.toHaveAttribute("tabindex");

  const headingLink = page.getByRole("heading", { name: "Configure Vector", exact: true }).getByRole("link");
  await expect(headingLink).toHaveAttribute("href", "#configure-vector");
  await headingLink.focus();
  await expect(headingLink).toBeFocused();
});
