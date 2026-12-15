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

  test("a sign out the server refuses keeps the session and says so", async ({ page }) => {
    await page.route("**/auth/logout", (route) =>
      route.fulfill({ status: 500, body: "nope" }),
    );

    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    await page.locator("#acctBtn").click();
    await page.locator('#acctMenu [data-m="signout"]').click();

    // The note is the only signal: the session is untouched, so the feed is still there.
    await expect(page.locator("#acctMenu .menu-note")).toHaveText(
      "Could not sign out. Try again.",
    );
    await expect(page.locator("#gate")).toHaveCount(0);
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();

    // A second attempt that succeeds must not be blocked by the first failure.
    await page.unroute("**/auth/logout");
    await page.route("**/auth/logout", (route) => route.fulfill({ status: 204, body: "" }));
    await page.locator('#acctMenu [data-m="signout"]').click();
    await expect(page.locator("#gate")).toBeVisible();
  });

  test("the orb closes its own menu on a second press", async ({ page }) => {
    await page.goto("/");
    const orb = page.locator("#acctBtn");
    await orb.click();
    await expect(page.locator("#acctMenu")).toBeVisible();
    await orb.click();
    await expect(page.locator("#acctMenu")).toHaveCount(0);
    await expect(orb).toHaveAttribute("aria-expanded", "false");
  });

  test("the menu announces itself as a menu", async ({ page }) => {
    await page.goto("/");
    const orb = page.locator("#acctBtn");
    await expect(orb).toHaveAttribute("aria-haspopup", "menu");
    await expect(orb).toHaveAttribute("aria-label", "Account menu");

    await orb.click();
    await expect(page.locator("#acctMenu")).toHaveAttribute("role", "menu");
    // Identity, four screens, sign out — a menu that lost one would still focus correctly.
    await expect(page.locator("#acctMenu [role='menuitem']")).toHaveCount(6);
    const labels = await page
      .locator("#acctMenu [role='menuitem']")
      .evaluateAll((items) => items.map((item) => (item.textContent ?? "").trim()));
    expect(labels.map((label) => label.replace(/\s+/g, " ")).slice(1)).toEqual([
      "Settings",
      "Connectors",
      "Import status",
      "Keyboard shortcuts",
      "Sign out",
    ]);
    // The identity line is two stacked elements, so read its halves rather than the join.
    await expect(page.locator("#acctMenu .menu-who strong")).toHaveText("Your account");
    await expect(page.locator("#acct-id")).toHaveText("Strands User");
    await expect(page.getByRole("menuitem", { name: /Settings/ })).not.toBeFocused();
    await expect(page.locator("#acctMenu .menu-head")).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await expect(page.getByRole("menuitem", { name: /^Settings$/ })).toBeFocused();
  });

  test("every screen entry lands on the screen it names", async ({ page }) => {
    await page.goto("/");

    // Settings, Connectors and Import status are three doors into the one surface that
    // shows them; the shortcut map is an overlay and must not navigate at all.
    for (const target of ["settings", "connectors", "imports"]) {
      await page.locator("#acctBtn").click();
      await page.locator(`#acctMenu [data-m="${target}"]`).click();
      await expect(page, `${target} did not reach settings`).toHaveURL(/\/settings$/);
      await expect(page.locator("#settings-title")).toBeVisible();
      await page.goBack();
      await expect(page.locator("#acctBtn")).toHaveAttribute("aria-expanded", "false");
    }

    const here = page.url();
    await page.locator("#acctBtn").click();
    await page.locator('#acctMenu [data-m="shortcuts"]').click();
    await expect(page.locator("#shortcut-map")).toBeVisible();
    expect(page.url(), "the shortcut map navigated").toBe(here);
    await page.locator("#shortcut-close").click();
    await expect(page.locator("#shortcut-map")).toHaveCount(0);

    await page.locator("#acctBtn").click();
    await page.locator("#acctMenu .menu-head").click();
    await expect(page).toHaveURL(/\/account$/);
  });

  test("typing V in a field does not flip the view under the field", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();

    await page.locator(".search-trigger").click();
    await page.locator("#search-input").fill("v");
    await page.keyboard.type("vs");
    await expect(page.locator("#search-input")).toHaveValue("vvs");

    await page.keyboard.press("Escape");
    await expect(page.locator("#search-sheet")).toHaveCount(0);
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    expect(await page.evaluate(() => localStorage.getItem("strands:view"))).toBeNull();
  });

  test("the selector is one tab stop and its arrows select", async ({ page }) => {
    await page.goto("/");
    const cards = page.locator('#viewSel [data-view="cards"]');
    const constel = page.locator('#viewSel [data-view="const"]');
    await expect(cards).toHaveAttribute("tabindex", "0");
    await expect(constel).toHaveAttribute("tabindex", "-1");

    await cards.focus();
    await page.keyboard.press("ArrowRight");
    await expect(constel).toHaveAttribute("aria-checked", "true");
    await expect(constel).toBeFocused();
    await expect(page.locator("#constellation-view")).toBeVisible();
    await expect(constel).toHaveAttribute("tabindex", "0");
    await expect(cards).toHaveAttribute("tabindex", "-1");
    expect(page.url()).toMatch(/\/$/);

    await page.keyboard.press("ArrowLeft");
    await expect(cards).toHaveAttribute("aria-checked", "true");
    await expect(cards).toBeFocused();
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
  });

  test("the constellation deep link still opens on that view", async ({ page }) => {
    await page.goto("/constellation");
    await expect(page.locator("#constellation-view")).toBeVisible();
    await expect(page.locator("#grid")).toHaveCount(0);
    expect(new URL(page.url()).pathname).toBe("/constellation");
  });

  test("an open menu keeps the page's shortcuts to itself", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    await page.locator("#acctBtn").click();
    await expect(page.locator("#acctMenu")).toBeVisible();

    // Both keys would otherwise act on the grid behind the menu.
    await page.keyboard.press("v");
    await page.keyboard.press("/");
    await expect(page.locator("#constellation-view")).toHaveCount(0);
    await expect(page.locator("#search-sheet")).toHaveCount(0);
    await expect(page.locator("#acctMenu")).toBeVisible();
    expect(await page.evaluate(() => localStorage.getItem("strands:view"))).toBeNull();

    // Tab is the one key that leaves: the focus moves on and the menu closes behind it.
    await page.keyboard.press("Tab");
    await expect(page.locator("#acctMenu")).toHaveCount(0);
    await expect(page.locator("#acctBtn")).toHaveAttribute("aria-expanded", "false");
  });

  test("leaving the page while the menu is open leaves nothing behind", async ({ page }) => {
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));

    await page.goto("/");
    await page.locator("#acctBtn").click();
    await expect(page.locator("#acctMenu")).toBeVisible();

    // The header unmounts with the menu still open; a listener left registered over a
    // dropped closure throws on the very next press.
    await page.locator(".brand").click();
    await expect(page.locator("#acctMenu")).toHaveCount(0);
    await page.mouse.click(8, 300);
    await page.keyboard.press("Escape");
    expect(errors).toEqual([]);
  });

  test("toggling away from the deep link stops claiming to be on it", async ({ page }) => {
    await page.goto("/constellation");
    await expect(page.locator("#constellation-view")).toBeVisible();

    await page.keyboard.press("v");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    await expect(page.locator("#constellation-view")).toHaveCount(0);
    expect(new URL(page.url()).pathname).toBe("/");

    // And back again: the selector is the only route to the graph from here.
    await page.keyboard.press("v");
    await expect(page.locator("#constellation-view")).toBeVisible();
    expect(new URL(page.url()).pathname).toBe("/");
  });

  test("a stored value the app does not know falls back to the grid", async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("strands:view", "sideways"));
    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();
    await expect(page.locator('#viewSel [data-view="cards"]')).toHaveAttribute(
      "aria-checked",
      "true",
    );
    await expect(page.locator("#constellation-view")).toHaveCount(0);
  });

  test("the menu fits a narrow viewport and the orb is a tap target", async ({
    page,
  }, testInfo) => {
    test.skip(testInfo.project.name !== "mobile-360", "narrow-viewport assertion");

    await page.goto("/");
    const orbBox = await page.locator("#acctBtn").boundingBox();
    expect(orbBox, "the orb has no box").not.toBeNull();
    expect(orbBox!.width).toBeGreaterThanOrEqual(40);
    expect(orbBox!.height).toBeGreaterThanOrEqual(40);

    await page.locator("#acctBtn").click();
    const menuBox = await page.locator("#acctMenu").boundingBox();
    const viewport = page.viewportSize();
    expect(menuBox, "the menu has no box").not.toBeNull();
    expect(menuBox!.x).toBeGreaterThanOrEqual(0);
    expect(menuBox!.x + menuBox!.width).toBeLessThanOrEqual(viewport!.width + 0.5);
    expect(menuBox!.y + menuBox!.height).toBeLessThanOrEqual(viewport!.height + 0.5);

    // Nothing may poke outside the document either — an overflowing menu is clipped, not
    // scrollable, and the last item would be unreachable.
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);
    await expect(page.locator('#acctMenu [data-m="signout"]')).toBeInViewport();
  });

  // Keep .brand, the search pill and .top-tools in separate columns at every header width.
  test("the header row never overlaps its own controls", async ({ page }, testInfo) => {
    test.skip(testInfo.project.name !== "desktop-1440", "viewport is overridden per width below");

    await page.goto("/");
    await expect(page.locator("#grid [data-tag-id]").first()).toBeVisible();

    const overlaps = (a: { x: number; width: number }, b: { x: number; width: number }) =>
      a.x < b.x + b.width && a.x + a.width > b.x;

    for (const width of [320, 390, 700, 768, 800, 900, 1024, 1312, 1440]) {
      await page.setViewportSize({ width, height: 1000 });
      const brand = await page.locator(".brand").boundingBox();
      const search = await page.locator(".search-trigger").boundingBox();
      const tools = await page.locator(".top-tools").boundingBox();
      expect(brand, `.brand has no box at ${width}px`).not.toBeNull();
      expect(search, `.search-trigger has no box at ${width}px`).not.toBeNull();
      expect(tools, `.top-tools has no box at ${width}px`).not.toBeNull();

      expect(overlaps(brand!, search!), `.brand overlaps .search-trigger at ${width}px`).toBe(
        false,
      );
      expect(overlaps(search!, tools!), `.search-trigger overlaps .top-tools at ${width}px`).toBe(
        false,
      );

      const { scrollWidth, clientWidth } = await page.evaluate(() => ({
        scrollWidth: document.documentElement.scrollWidth,
        clientWidth: document.documentElement.clientWidth,
      }));
      expect(
        scrollWidth,
        `page scrolls horizontally at ${width}px: ${scrollWidth}px content in a ${clientWidth}px viewport`,
      ).toBeLessThanOrEqual(clientWidth);
    }
  });
});
