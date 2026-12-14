import { expect, test, type Page, type Route } from "@playwright/test";

import { PROFILE, signedIn } from "../support/session";
import { awaitSplashGone } from "../support/splash";

// The WhatsApp picker runs against a stubbed API: the served bundle has no bridge behind it, so
// the spec owns what `GET /api/v1/whatsapp` reports and records the writes that follow. What this
// file pins is the selector's behaviour — default picks, search, select-all, add-by-number, the
// import pair, and the honest zero-chat state — not the bridge itself.

const JID_DIRECT = "15550001111@s.whatsapp.net";
const JID_GROUP = "120363000000000001@g.us";
const JID_ADDED = "15550009999@s.whatsapp.net";

type Chat = {
  jid: string;
  display_name: string | null;
  is_group: boolean;
  allowed: boolean;
  buffered_messages: number;
  member_count: number;
};

const chats: Chat[] = [
  {
    jid: JID_DIRECT,
    display_name: "Sam Okonkwo",
    is_group: false,
    allowed: true,
    buffered_messages: 12,
    member_count: 0,
  },
  {
    jid: JID_GROUP,
    display_name: "Lagos trip",
    is_group: true,
    allowed: false,
    buffered_messages: 3,
    member_count: 8,
  },
];

function status(rows: Chat[]) {
  return {
    state: { state: "linked" },
    disclosure: "Messages stay on your machine.",
    allowlist: rows.filter((row) => row.allowed).map((row) => row.jid),
    chats: rows,
    last_sync_at: "2026-11-15T12:00:00Z",
    last_error: null,
  };
}

function json(route: Route, body: unknown, statusCode = 200) {
  return route.fulfill({
    status: statusCode,
    contentType: "application/json",
    body: JSON.stringify(body),
  });
}

// Stubs the picker's reads and records its writes. `onImport` decides what the import pair
// receives so a spec can assert on both requests rather than only on the receipt.
async function stubApi(
  page: Page,
  options: { rows?: () => Chat[]; onImport?: (seen: string[]) => void } = {},
) {
  const rows = options.rows ?? (() => chats);
  const seen: string[] = [];

  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;

    if (path.endsWith("/me")) return json(route, PROFILE);
    if (path.endsWith("/categories")) return json(route, []);
    if (path.endsWith("/tags") && request.method() === "GET") return json(route, []);

    if (path.endsWith("/whatsapp") && request.method() === "GET") {
      return json(route, status(rows()));
    }

    if (path.endsWith("/whatsapp/chats") && request.method() === "POST") {
      const body = request.postDataJSON() as { number: string; display_name: string | null };
      seen.push(`chats ${body.number}`);
      return json(route, status([...rows(), {
        jid: JID_ADDED,
        display_name: body.number,
        is_group: false,
        allowed: true,
        buffered_messages: 0,
        member_count: 0,
      }]));
    }

    if (path.endsWith("/whatsapp/allowlist") && request.method() === "PUT") {
      const body = request.postDataJSON() as { jids: string[] };
      seen.push(`allowlist ${[...body.jids].sort().join(",")}`);
      return json(route, status(rows()));
    }

    if (path.endsWith("/whatsapp/import") && request.method() === "POST") {
      seen.push("import");
      options.onImport?.(seen);
      return json(route, {
        chats_imported: body_count(seen),
        chats_skipped: 0,
        notes_created: 21,
        media_skipped: 1,
        allowlist_empty: false,
      });
    }

    return route.fulfill({ status: 404, body: "unexpected request" });
  });

  return seen;
}

// The receipt counts what the allowlist PUT carried, so a wrong pick set is visible there too.
function body_count(seen: string[]): number {
  const put = seen.find((entry) => entry.startsWith("allowlist "));
  if (!put) return 0;
  const jids = put.slice("allowlist ".length);
  return jids.length === 0 ? 0 : jids.split(",").length;
}

async function openPicker(page: Page) {
  await page.goto("/connectors/whatsapp/import");
  await expect(page.locator('[data-testid="whatsapp-import-pick"]')).toBeVisible();
  await awaitSplashGone(page);
}

test.use({ storageState: signedIn });

test.describe("whatsapp conversation picker", () => {
  test("picks the allowlisted chats and imports exactly those", async ({ page }) => {
    const seen = await stubApi(page);
    await openPicker(page);

    await expect(page.locator('[data-testid="wa-chat-count"]')).toHaveText("2 conversations");
    // The server allowlist is the default pick: one of the two rows starts ticked.
    await expect(page.locator('[data-testid="wa-chat-row"][aria-checked="true"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(2);

    await page.locator('[data-testid="wa-chat-select-all"]').click();
    await expect(page.locator('[data-testid="wa-chat-row"][aria-checked="true"]')).toHaveCount(2);
    await expect(page.locator('[data-testid="wa-chat-import"]')).toHaveText("Import 2 conversations");

    await page.locator('[data-testid="wa-chat-import"]').click();
    await expect(page.locator('[data-testid="wa-import-result"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-result"]')).toContainText("Imported 2");

    // Allowlist first, import second: the server refuses an import with nothing picked.
    expect(seen).toEqual([`allowlist ${[JID_DIRECT, JID_GROUP].sort().join(",")}`, "import"]);
  });

  test("search narrows the rows and select-all only takes what is visible", async ({ page }) => {
    await stubApi(page);
    await openPicker(page);

    await page.locator('[data-testid="wa-chat-clear"]').click();
    await expect(page.locator('[data-testid="wa-chat-row"][aria-checked="true"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="wa-chat-import"]')).toBeDisabled();

    // Case-insensitive, client-side: no request leaves the page for a keystroke.
    await page.locator('[data-testid="wa-chat-search"]').fill("lagos");
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveAttribute("data-jid", JID_GROUP);
    await expect(page.locator('[data-testid="wa-chat-group-badge"]')).toBeVisible();

    await page.locator('[data-testid="wa-chat-select-all"]').click();
    await expect(page.locator('[data-testid="wa-chat-import"]')).toHaveText("Import 1 conversation");

    await page.locator('[data-testid="wa-chat-search"]').fill("nobody by that name");
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(0);
  });

  test("a row toggles from the keyboard and the footer follows", async ({ page }) => {
    await stubApi(page);
    await openPicker(page);

    await page.locator('[data-testid="wa-chat-search"]').fill("Lagos");
    const row = page.locator('[data-testid="wa-chat-row"]');
    await row.focus();
    await page.keyboard.press("Enter");
    await expect(row).toHaveAttribute("aria-checked", "true");
    await page.keyboard.press(" ");
    await expect(row).toHaveAttribute("aria-checked", "false");
    // Narrowing the list does not drop a pick that is now off screen: the direct chat stays
    // ticked, so the footer keeps counting it.
    await expect(page.locator('[data-testid="wa-chat-import"]')).toHaveText("Import 1 conversation");
  });

  test("adding a chat by number takes the server's payload and ticks the new row", async ({ page }) => {
    const seen = await stubApi(page);
    await openPicker(page);

    // The add route is the only way in for a chat the phone never pushed: the row has to show up
    // without a reload, and it arrives already allowlisted.
    await page.locator('[data-testid="wa-chat-add-input"]').fill("+1 555 000 9999");
    await page.locator('[data-testid="wa-chat-add-submit"]').click();

    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(3);
    const added = page.locator(`[data-testid="wa-chat-row"][data-jid="${JID_ADDED}"]`);
    await expect(added).toHaveAttribute("aria-checked", "true");
    await expect(page.locator('[data-testid="wa-chat-count"]')).toHaveText("3 conversations");
    expect(seen).toContain("chats +1 555 000 9999");
  });

  test("a rejected number shows the server's sentence under the field", async ({ page }) => {
    await stubApi(page);
    await page.unroute("**/api/v1/**");
    await page.route("**/api/v1/**", async (route) => {
      const path = new URL(route.request().url()).pathname;
      if (path.endsWith("/me")) return json(route, PROFILE);
      if (path.endsWith("/whatsapp/chats")) {
        return json(route, { error: "That number has no WhatsApp account." }, 400);
      }
      return json(route, status(chats));
    });
    await openPicker(page);

    await page.locator('[data-testid="wa-chat-add-input"]').fill("+1 555 000 0001");
    await page.locator('[data-testid="wa-chat-add-submit"]').click();
    await expect(page.locator('[data-testid="wa-chat-add-error"]')).toHaveText(
      "That number has no WhatsApp account.",
    );
  });

  test("zero chats says the history is missing and still offers both ways forward", async ({ page }) => {
    await stubApi(page, { rows: () => [] });
    await openPicker(page);

    await expect(page.locator('[data-testid="wa-chat-count"]')).toHaveText("0 conversations");
    await expect(
      page.locator('[data-testid="import-zero-chats"][data-whatsapp-gate="linked-empty"]'),
    ).toContainText("WhatsApp history has not synced yet.");
    // Both ways out stay on screen: add a chat by number, or ask the phone again.
    await expect(page.locator('[data-testid="wa-chat-add-input"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-chat-sync"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-chat-import"]')).toBeDisabled();
  });

  test("an empty allowlist lists chats, needs a pick, then enables import", async ({ page }) => {
    const unpicked = chats.map((row) => ({ ...row, allowed: false }));
    await stubApi(page, { rows: () => unpicked });
    await openPicker(page);

    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(2);
    await expect(page.locator('[data-testid="wa-chat-row"][aria-checked="true"]')).toHaveCount(0);
    await expect(page.locator("#import-summary")).toHaveText("Nothing selected yet");
    await expect(page.locator('[data-testid="wa-chat-import"]')).toBeDisabled();

    await page.locator(`[data-testid="wa-chat-row"][data-jid="${JID_GROUP}"]`).click();

    await expect(
      page.locator(`[data-testid="wa-chat-row"][data-jid="${JID_GROUP}"]`),
    ).toHaveAttribute("aria-checked", "true");
    await expect(page.locator("#import-summary")).toHaveText("Import 1 conversation");
    await expect(page.locator('[data-testid="wa-chat-import"]')).toBeEnabled();
  });

  test("captures the picker at desktop and phone widths", async ({ page }, testInfo) => {
    test.skip(testInfo.project.name !== "desktop-1440", "one capture set, both widths in it");
    await stubApi(page);
    await page.setViewportSize({ width: 1440, height: 1000 });
    await openPicker(page);
    await page.screenshot({
      path: "captures/whatsapp-choose-chats.png",
      fullPage: true,
    });

    await page.setViewportSize({ width: 360, height: 800 });
    await page.locator('[data-testid="wa-chat-row"]').first().scrollIntoViewIfNeeded();
    await page.screenshot({
      path: "captures/whatsapp-choose-chats-mobile.png",
      fullPage: true,
    });
  });
});
