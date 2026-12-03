import { expect, test, type Page, type Route } from "@playwright/test";

import { PROFILE, signedIn } from "../support/session";
import { awaitSplashGone } from "../support/splash";

// The album picker runs against a stubbed collections API: the served bundle has no Google
// grant behind it, so the spec owns the album list and records what the form sends. What this
// file pins is the screen's behaviour — the grid, the counts, creating an album, an empty
// account, and opening one album's photos — not Google's picker.

/// The Photos row as the server describes it, so the panel — and the albums link it carries —
/// renders the way it does in the app.
const PHOTOS_CONNECTOR = {
  id: "photos",
  label: "Google Photos",
  scopes: ["https://www.googleapis.com/auth/photometadata"],
  status: "connected",
  error: null,
};

/// A 1x1 transparent PNG, so covers are asserted by pixels rather than by src alone.
const PNG_PIXEL =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

const NOTE_A = "11111111-1111-4111-8111-111111111111";
const NOTE_B = "22222222-2222-4222-8222-222222222222";
const ALBUM_ID = "33333333-3333-4333-8333-333333333333";
const EMPTY_ALBUM_ID = "44444444-4444-4444-8444-444444444444";

type Album = {
  id: string;
  name: string;
  item_count: number;
  cover_note_id: string | null;
  last_added_at: string | null;
};

const albums: Album[] = [
  {
    id: ALBUM_ID,
    name: "Lisbon",
    item_count: 1,
    cover_note_id: NOTE_A,
    last_added_at: "2026-11-15T12:00:00Z",
  },
  {
    id: EMPTY_ALBUM_ID,
    name: "Kitchen rebuild",
    item_count: 0,
    cover_note_id: null,
    last_added_at: null,
  },
];

function json(route: Route, body: unknown, statusCode = 200) {
  return route.fulfill({
    status: statusCode,
    contentType: "application/json",
    body: JSON.stringify(body),
  });
}

// Serves the reads and records the writes, so a create can be asserted by name rather than by
// whether the grid merely grew.
async function stubApi(
  page: Page,
  options: { albums?: () => Album[]; failList?: boolean } = {},
): Promise<string[]> {
  const current = options.albums ?? (() => albums);
  const seen: string[] = [];

  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;

    if (path.endsWith("/me")) return json(route, PROFILE);
    if (path.endsWith("/connectors") && request.method() === "GET") {
      return json(route, [PHOTOS_CONNECTOR]);
    }
    if (path.endsWith("/categories")) return json(route, []);
    if (path.endsWith("/tags") && request.method() === "GET") return json(route, []);

    if (path.endsWith("/collections") && request.method() === "GET") {
      if (options.failList) return json(route, { error: "database is unavailable" }, 500);
      return json(route, current());
    }

    if (path.endsWith("/collections") && request.method() === "POST") {
      const body = request.postDataJSON() as { name: string };
      seen.push(`create ${body.name}`);
      return json(route, {
        id: "55555555-5555-4555-8555-555555555555",
        name: body.name,
        item_count: 0,
        cover_note_id: null,
        last_added_at: null,
      });
    }

    if (path.endsWith(`/collections/${ALBUM_ID}/items`) && request.method() === "GET") {
      return json(route, [
        { note_id: NOTE_A, starred: false, is_screenshot: false, added_at: "2026-11-15T12:00:00Z" },
        { note_id: NOTE_B, starred: true, is_screenshot: true, added_at: "2026-11-14T12:00:00Z" },
      ]);
    }

    if (path.endsWith(`/collections/${EMPTY_ALBUM_ID}/items`) && request.method() === "GET") {
      return json(route, []);
    }

    // A real pixel, so a cover that never loads fails the assertion below instead of passing on
    // its src alone.
    if (path.endsWith("/thumbnail")) {
      return route.fulfill({
        status: 200,
        contentType: "image/png",
        body: Buffer.from(PNG_PIXEL, "base64"),
      });
    }

    return route.fulfill({ status: 404, body: `unexpected request ${path}` });
  });

  return seen;
}

test.use({ storageState: signedIn });

test.describe("Google Photos album picker", () => {
  test("lists the albums with their counts and covers", async ({ page }) => {
    await stubApi(page);
    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);

    const grid = page.getByTestId("album-grid");
    await expect(grid).toBeVisible();

    const cards = grid.getByTestId("collection-card");
    await expect(cards).toHaveCount(2);
    await expect(cards.nth(0)).toContainText("Lisbon");
    await expect(cards.nth(1)).toContainText("Kitchen rebuild");

    // The count is pluralised in one place, so zero and one read differently.
    await expect(cards.nth(0).getByTestId("collection-count")).toHaveText("1 photo");
    await expect(cards.nth(1).getByTestId("collection-count")).toHaveText("0 photos");

    // Only an album with a member note can show a cover; the blank one keeps the same box.
    const cover = cards.nth(0).locator("img.album-cover");
    await expect(cover).toHaveAttribute("src", `/api/v1/notes/${NOTE_A}/thumbnail`);
    await expect
      .poll(() => cover.evaluate((img: HTMLImageElement) => img.naturalWidth))
      .toBeGreaterThan(0);
    await expect(cards.nth(1).locator("img.album-cover")).toHaveCount(0);
    await expect(cards.nth(1).locator(".album-cover-empty")).toHaveCount(1);
  });

  test("creating an album sends the trimmed name and refreshes the grid", async ({ page }) => {
    let list = albums;
    const seen = await stubApi(page, { albums: () => list });

    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);

    await page.getByTestId("collection-name-input").fill("  Porto  ");
    // The button waits for a non-blank name rather than sending one and showing a 400.
    await expect(page.getByTestId("collection-create")).toBeEnabled();

    list = [
      ...albums,
      {
        id: "55555555-5555-4555-8555-555555555555",
        name: "Porto",
        item_count: 0,
        cover_note_id: null,
        last_added_at: null,
      },
    ];
    await page.getByTestId("collection-create").click();

    await expect(page.getByTestId("album-grid").getByTestId("collection-card")).toHaveCount(3);
    expect(seen).toEqual(["create Porto"]);
    await expect(page.getByTestId("collection-name-input")).toHaveValue("");
  });

  test("an account with no albums gets an empty state, not a blank page", async ({ page }) => {
    await stubApi(page, { albums: () => [] });

    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);

    await expect(page.getByTestId("collections-empty")).toBeVisible();
    await expect(page.getByTestId("album-grid")).toHaveCount(0);
    // The form stays: naming an album is the way out of this state.
    await expect(page.getByTestId("collection-create")).toBeDisabled();
  });

  test("opening an album shows its photos and goes back to the grid", async ({ page }) => {
    await stubApi(page);

    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);

    await page.getByTestId("collection-card").first().click();

    const album = page.getByTestId("album-view");
    await expect(album).toBeVisible();
    await expect(page.getByTestId("album-count")).toHaveText("2 photos");

    const items = page.getByTestId("album-item");
    await expect(items).toHaveCount(2);
    await expect(items.first()).toHaveAttribute(
      "src",
      `/api/v1/notes/${NOTE_A}/thumbnail`,
    );

    await page.getByTestId("album-back").click();
    await expect(page.getByTestId("album-grid")).toBeVisible();
  });

  test("an empty album says so instead of an empty grid", async ({ page }) => {
    await stubApi(page);

    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);

    await page.getByTestId("collection-card").nth(1).click();

    await expect(page.getByTestId("album-empty")).toBeVisible();
    await expect(page.getByTestId("album-item")).toHaveCount(0);
  });

  test("a failed album list still lets the user name one and leave", async ({ page }) => {
    await stubApi(page, { failList: true });
    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);

    await expect(page.getByText("Could not read the albums")).toBeVisible();
    await expect(page.getByTestId("collection-name-input")).toBeVisible();
    await expect(page.getByTestId("photos-import-start-pick")).toBeVisible();
  });

  test("the Photos row links here, so the albums are reachable without a typed URL", async ({
    page,
  }) => {
    await stubApi(page);
    await page.goto("/");
    await expect(page.locator("#account-link")).toBeVisible();
    await page.keyboard.press(",");
    await expect(page).toHaveURL(/\/settings$/);

    const link = page.getByTestId("photos-albums-link");
    await expect(link).toBeVisible();
    await link.click();

    await expect(page).toHaveURL(/\/connectors\/photos\/import$/);
    await expect(page.getByTestId("album-grid")).toBeVisible();
  });

  test("captures the album grid", async ({ page }, testInfo) => {
    await stubApi(page);

    await page.goto("/connectors/photos/import");
    await awaitSplashGone(page);
    await expect(page.getByTestId("album-grid")).toBeVisible();

    await page.screenshot({
      path: `captures/${testInfo.project.name}-photos-albums.png`,
      fullPage: true,
    });
  });
});
