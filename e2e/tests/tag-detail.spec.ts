import { expect, test } from "@playwright/test";

import { awaitSplashGone } from "../support/splash";

// Runs against the release Wasm bundle CI just built (see home.spec.ts). Covers T6: opening
// a tag's detail view from the grid, the card fields, and the collapsible path stack.
test.describe("tag detail", () => {
  test("opens a tag card from the grid and shows its fields", async ({
    page,
  }, testInfo) => {
    await page.goto("/");

    const firstTag = page.locator("#grid [data-tag-id]").first();
    const tagId = await firstTag.getAttribute("data-tag-id");
    await firstTag.click();

    await expect(page).toHaveURL(new RegExp(`/tags/${tagId}$`));

    const card = page.locator("#tag-detail");
    await expect(card).toBeVisible();
    await expect(page.locator("#detail-name")).not.toBeEmpty();
    await expect(page.locator(".detail-category")).toBeVisible();
    await expect(page.locator(".detail-count")).toContainText(/thread/);
    await expect(page.locator(".detail-age")).toContainText("Active");

    const pathStack = page.locator("#path-stack");
    await expect(pathStack).toBeVisible();

    const entries = page.locator("[data-path-entry]");
    await expect(entries.first()).toBeVisible();
    await expect(page.locator("[data-path-segments]").first()).toBeVisible();

    const thumb = page.locator(".path-thumb").first();
    await expect(thumb).toBeVisible();
    await expect(thumb).toHaveJSProperty("complete", true);
    const width = await thumb.evaluate((img: HTMLImageElement) => img.naturalWidth);
    expect(width).toBeGreaterThan(0);

    await awaitSplashGone(page);
    await page.screenshot({
      path: `captures/${testInfo.project.name}-tag-detail.png`,
      fullPage: true,
    });

    // back navigation (browser history, driven by dioxus-router) returns to the grid
    await page.goBack();
    await expect(page.locator("#grid [data-tag-id]")).toHaveCount(16);
  });

  test("a thumbnail opens the media and Escape closes it", async ({
    page,
  }, testInfo) => {
    await page.goto("/");
    await page.locator("#grid [data-tag-id]").first().click();
    await awaitSplashGone(page);

    // the row's preview is a real button, so a keyboard user opens it with Enter
    const thumb = page.locator(".path-thumb-btn").first();
    await expect(thumb).toBeVisible();
    await thumb.focus();
    await page.keyboard.press("Enter");

    const viewer = page.getByRole("dialog");
    await expect(viewer).toBeVisible();
    const image = viewer.locator("img");
    await expect(image).toHaveJSProperty("complete", true);
    expect(
      await image.evaluate((img: HTMLImageElement) => img.naturalWidth),
    ).toBeGreaterThan(0);

    await page.screenshot({
      path: `captures/${testInfo.project.name}-media-viewer.png`,
    });

    await page.keyboard.press("Escape");
    await expect(viewer).toHaveCount(0);
  });

  test("the archive control stays inside the viewport", async ({
    page,
  }, testInfo) => {
    test.skip(testInfo.project.name !== "mobile-360", "narrow-viewport assertion");

    await page.goto("/");
    await page.locator("#grid [data-tag-id]").first().click();
    await expect(page.locator(".path-archive").first()).toBeVisible();

    const edges = await page.evaluate(() => {
      const archive = document.querySelector(".path-archive")!.getBoundingClientRect();
      const summary = document.querySelector(".path-summary")!.getBoundingClientRect();
      return {
        archiveRight: archive.x + archive.width,
        summaryLeft: summary.x,
        summaryRight: summary.x + summary.width,
        viewportWidth: window.innerWidth,
      };
    });
    expect(
      edges.archiveRight,
      `archive control runs off screen: right edge ${edges.archiveRight}px in a ${edges.viewportWidth}px viewport`,
    ).toBeLessThanOrEqual(edges.viewportWidth);
    expect(edges.summaryLeft).toBeGreaterThanOrEqual(0);
    expect(edges.summaryRight).toBeLessThanOrEqual(edges.viewportWidth);
  });

  test("a path entry collapses and expands independently", async ({
    page,
  }) => {
    await page.goto("/");
    await page.locator("#grid [data-tag-id]").first().click();

    const firstSummary = page.locator("[data-path-entry]").first().locator(".path-summary");
    await expect(firstSummary).toHaveAttribute("aria-expanded", "true");
    await expect(page.locator("[data-path-segments]").first()).toBeVisible();

    await firstSummary.click();
    await expect(firstSummary).toHaveAttribute("aria-expanded", "false");
    await expect(page.locator("[data-path-segments]")).toHaveCount(
      (await page.locator("[data-path-entry]").count()) - 1,
    );
  });
});
