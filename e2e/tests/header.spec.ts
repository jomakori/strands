import { expect, test } from "@playwright/test";

import { awaitSplashGone } from "../support/splash";

// T36: the feed swaps between cards and the constellation inside the page, and the account
// screen moved from a footer link into the header orb. `serve.py` answers the grid reads; only
// the identity probe and the sign-out call are stubbed here, so what is asserted is the shipped
// bundle's own behaviour — and every field `Profile` requires is present, or the screen would
// render nothing and the assertions below would pass against an empty page.
const PROFILE = {
  id: "5f0c1f7a-0000-4000-8000-0000000000b1",
  email: "strands@example.test",
  name: "Strands User",
  provider: "google",
  avatar_url: null,
};

test.describe("header: view selector and account menu", () => {
  test.beforeEach(async ({ page }) => {
    await page.route("**/api/v1/me", (route) =>
      route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify(PROFILE),
      }),
    );
    // The graph reads judged pairs; an empty list still draws every tag, which is all this
    // spec needs to prove the view swapped in place.
    await page.route("**/api/v1/links", (route) =>
      route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
    );
  });

  test("the selector swaps the feed in place and leaves the URL alone", async ({
    page,
  }, testInfo) => {
    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();

    const url = page.url();
    const cards = page.locator('#viewSel [data-view="cards"]');
    const constellation = page.locator('#viewSel [data-view="const"]');
    await expect(cards).toHaveAttribute("aria-checked", "true");
    await expect(constellation).toHaveAttribute("aria-checked", "false");

    await constellation.click();
    await expect(page.locator("#constellation-view")).toBeVisible();
    await expect(page.locator("#grid")).toHaveCount(0);
    await expect(constellation).toHaveAttribute("aria-checked", "true");
    expect(page.url(), "switching the view navigated").toBe(url);
    expect(await page.evaluate(() => localStorage.getItem("strands:view"))).toBe("const");

    await awaitSplashGone(page);
    await page.screenshot({
      path: `captures/${testInfo.project.name}-constellation-view.png`,
    });

    await cards.click();
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    await expect(page.locator("#constellation-view")).toHaveCount(0);
    await expect(cards).toHaveAttribute("aria-checked", "true");
    expect(page.url(), "switching the view navigated").toBe(url);
    expect(await page.evaluate(() => localStorage.getItem("strands:view"))).toBe("cards");

    await awaitSplashGone(page);
    await page.locator(".top-row").screenshot({
      path: `captures/${testInfo.project.name}-header.png`,
    });
  });

  test("the stored choice survives a reload, and V toggles it", async ({ page }) => {
    await page.goto("/");
    await page.locator('#viewSel [data-view="const"]').click();
    await expect(page.locator("#constellation-view")).toBeVisible();

    await page.reload();
    await expect(page.locator("#constellation-view")).toBeVisible();
    await expect(page.locator('#viewSel [data-view="const"]')).toHaveAttribute(
      "aria-checked",
      "true",
    );

    // The keymap's V binding, not a second document listener: one press flips it either way.
    await page.keyboard.press("v");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    expect(await page.evaluate(() => localStorage.getItem("strands:view"))).toBe("cards");

    await page.keyboard.press("v");
    await expect(page.locator("#constellation-view")).toBeVisible();
    expect(await page.evaluate(() => localStorage.getItem("strands:view"))).toBe("const");
  });

  test("the orb opens its menu, takes focus and gives it back on Escape", async ({
    page,
  }, testInfo) => {
    await page.goto("/");
    const orb = page.locator("#acctBtn");
    await expect(orb).toHaveAttribute("aria-expanded", "false");
    await expect(page.locator("#acctMenu")).toHaveCount(0);

    await orb.click();
    const menu = page.locator("#acctMenu");
    await expect(menu).toBeVisible();
    await expect(orb).toHaveAttribute("aria-expanded", "true");
    await expect(page.locator("#acctMenu .menu-head")).toBeFocused();
    // A real identity line, never an empty span.
    await expect(page.locator("#acct-id")).toHaveText(PROFILE.name);

    await awaitSplashGone(page);
    await page.screenshot({ path: `captures/${testInfo.project.name}-menu.png` });

    await page.keyboard.press("ArrowDown");
    await expect(page.locator('#acctMenu [data-m="settings"]')).toBeFocused();
    await page.keyboard.press("ArrowUp");
    await expect(page.locator("#acctMenu .menu-head")).toBeFocused();
    await page.keyboard.press("ArrowUp");
    await expect(page.locator('#acctMenu [data-m="signout"]')).toBeFocused();

    await page.keyboard.press("Escape");
    await expect(page.locator("#acctMenu")).toHaveCount(0);
    await expect(orb).toHaveAttribute("aria-expanded", "false");
    await expect(orb).toBeFocused();

    // A press outside the orb and the menu closes it too.
    await orb.click();
    await expect(menu).toBeVisible();
    await page.locator("#feed-count").click();
    await expect(page.locator("#acctMenu")).toHaveCount(0);
  });

  test("a menu item navigates and the menu closes behind it", async ({ page }) => {
    await page.goto("/");
    await page.locator("#acctBtn").click();
    await page.locator('#acctMenu [data-m="imports"]').click();

    await expect(page).toHaveURL(/\/settings$/);
    await expect(page.locator("#settings-title")).toBeVisible();
    await expect(page.locator("#acctMenu")).toHaveCount(0);

    // The orb belongs to the feed header, so coming back must show it closed rather than
    // still expanded from the visit that navigated away.
    await page.goBack();
    await expect(page.locator("#acctBtn")).toHaveAttribute("aria-expanded", "false");
    await expect(page.locator("#acctMenu")).toHaveCount(0);
  });

  test("sign out posts /auth/logout and lands on the gate", async ({ page }) => {
    const calls: string[] = [];
    await page.route("**/auth/logout", (route) => {
      calls.push(`${route.request().method()} ${new URL(route.request().url()).pathname}`);
      return route.fulfill({ status: 204, body: "" });
    });

    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();

    await page.locator("#acctBtn").click();
    await page.locator('#acctMenu [data-m="signout"]').click();

    await expect(page.locator("#gate")).toBeVisible();
    await expect(page.locator("#sign-in")).toBeVisible();
    await expect(page.locator("#acctBtn")).toHaveCount(0);
    expect(calls).toEqual(["POST /auth/logout"]);
  });
});
