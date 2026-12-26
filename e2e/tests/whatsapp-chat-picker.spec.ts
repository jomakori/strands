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
const ID_DIRECT = "pn:15550001111";
const ID_GROUP = `jid:${JID_GROUP}`;
const ID_ADDED = "pn:15550009999";
const JID_MERGED_PN = "15551234567@s.whatsapp.net";
const JID_MERGED_LID = "12345@lid";
const ID_MERGED = "pn:15551234567";
const JID_UNMAPPED_LID = "77777@lid";
const ID_UNMAPPED = `jid:${JID_UNMAPPED_LID}`;

type Chat = {
  id: string;
  display_name: string | null;
  is_group: boolean;
  phone_numbers: string[];
  aliases: string[];
  allowed: boolean;
  identity_state: "resolved" | "unmapped" | "standalone";
  buffered_messages: number;
  messages: { imported: number; pending: number; total: number };
  members: {
    state: "unknown" | "loading" | "ready" | "error" | "not_applicable";
    count: number | null;
    fetched_at: string | null;
    error: string | null;
    members: unknown[];
  };
  // Per-chat history backfill job (ticket STRD-97). A chat with no job yet
  // reports the idle default, mirroring the server's `#[serde(default)]`.
  backfill: {
    state: string;
    pages: number;
    added: number;
    last_error: string | null;
  };
};

/** The idle default a chat reports before any backfill job has ever run. */
function idleBackfill(): Chat["backfill"] {
  return { state: "idle", pages: 0, added: 0, last_error: null };
}

type Member = {
  jid: string;
  display_name: string | null;
  phone_number: string | null;
  is_admin: boolean;
  alias_jids: string[];
};

type Roster = {
  state: "unknown" | "loading" | "ready" | "error" | "not_applicable";
  count: number | null;
  fetched_at: string | null;
  error: string | null;
  members: Member[];
};

const chats: Chat[] = [
  {
    id: ID_DIRECT,
    display_name: "Sam Okonkwo",
    is_group: false,
    phone_numbers: ["15550001111"],
    aliases: [JID_DIRECT],
    allowed: true,
    identity_state: "resolved",
    buffered_messages: 12,
    messages: { imported: 0, pending: 0, total: 0 },
    members: {
      state: "not_applicable",
      count: null,
      fetched_at: null,
      error: null,
      members: [],
    },
    backfill: idleBackfill(),
  },
  {
    id: ID_GROUP,
    display_name: "Lagos trip",
    is_group: true,
    phone_numbers: [],
    aliases: [JID_GROUP],
    allowed: false,
    identity_state: "standalone",
    buffered_messages: 3,
    messages: { imported: 0, pending: 0, total: 0 },
    members: {
      state: "unknown",
      count: null,
      fetched_at: null,
      error: null,
      members: [],
    },
    backfill: idleBackfill(),
  },
];

function mergedIdentity(): Chat {
  return {
    id: ID_MERGED,
    display_name: "Joel Makori",
    is_group: false,
    phone_numbers: ["15551234567"],
    aliases: [JID_MERGED_PN, JID_MERGED_LID],
    allowed: false,
    identity_state: "resolved",
    buffered_messages: 0,
    messages: { imported: 0, pending: 0, total: 0 },
    members: {
      state: "not_applicable",
      count: null,
      fetched_at: null,
      error: null,
      members: [],
    },
    backfill: idleBackfill(),
  };
}

function unmappedIdentity(): Chat {
  return {
    id: ID_UNMAPPED,
    display_name: "Visitor",
    is_group: false,
    phone_numbers: [],
    aliases: [JID_UNMAPPED_LID],
    allowed: false,
    identity_state: "unmapped",
    buffered_messages: 0,
    messages: { imported: 0, pending: 0, total: 0 },
    members: {
      state: "not_applicable",
      count: null,
      fetched_at: null,
      error: null,
      members: [],
    },
    backfill: idleBackfill(),
  };
}

/** A chat with no messages yet (ticket STRD-97): still listed, `allowed=false`, and its
 * backfill row is replaced by the "select to backfill" hint rather than a job summary. */
function zeroMessageIdentity(overrides: Partial<Chat> = {}): Chat {
  return {
    id: "pn:15559990000",
    display_name: "New Contact",
    is_group: false,
    phone_numbers: ["15559990000"],
    aliases: ["15559990000@s.whatsapp.net"],
    allowed: false,
    identity_state: "resolved",
    buffered_messages: 0,
    messages: { imported: 0, pending: 0, total: 0 },
    members: {
      state: "not_applicable",
      count: null,
      fetched_at: null,
      error: null,
      members: [],
    },
    backfill: idleBackfill(),
    ...overrides,
  };
}

/** A chat with a live or finished backfill job (ticket STRD-97): allowed and with
 * some history already, so `should_show_backfill` renders the job summary branch
 * rather than the zero-message hint. */
function backfillChat(overrides: Partial<Chat> = {}): Chat {
  return {
    id: ID_DIRECT,
    display_name: "Sam Okonkwo",
    is_group: false,
    phone_numbers: ["15550001111"],
    aliases: [JID_DIRECT],
    allowed: true,
    identity_state: "resolved",
    buffered_messages: 0,
    messages: { imported: 40, pending: 0, total: 40 },
    members: {
      state: "not_applicable",
      count: null,
      fetched_at: null,
      error: null,
      members: [],
    },
    backfill: idleBackfill(),
    ...overrides,
  };
}

function status(rows: Chat[], allowedJids?: Iterable<string>) {
  const allowlist = new Set(
    allowedJids ?? rows.filter((row) => row.allowed).flatMap((row) => row.aliases),
  );
  return {
    state: { state: "linked" },
    disclosure: "Messages stay on your machine.",
    allowlist: [...allowlist],
    chats: rows.map((row) => ({
      ...row,
      allowed: row.aliases.length > 0 && row.aliases.every((alias) => allowlist.has(alias)),
    })),
    last_sync_at: "2026-11-15T12:00:00Z",
    last_error: null,
    enrichment: { pending: 0, running: false },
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
  options: {
    rows?: () => Chat[];
    allowlist?: string[];
    members?: (jid: string) => Roster;
    onImport?: (seen: string[]) => void;
    sync?: { status: number; body: unknown };
    // Ticket STRD-97: the status snapshot the retry route should return after
    // a successful retry (defaults to the current rows unchanged).
    onRetry?: (body: { identity?: string; jid?: string }, rows: Chat[]) => Chat[] | void;
    // Ticket STRD-97: delay the retry response so a spec can observe the
    // button's transient "Retrying…"/disabled state before it resolves.
    retryDelayMs?: number;
  } = {},
) {
  const rows = options.rows ?? (() => chats);
  const addedRows: Chat[] = [];
  const currentRows = () => [...rows(), ...addedRows];
  const allowlist = new Set<string>(
    options.allowlist ?? rows().filter((row) => row.allowed).flatMap((row) => row.aliases),
  );
  const seen: string[] = [];

  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;

    if (path.endsWith("/me")) return json(route, PROFILE);
    if (path.endsWith("/categories")) return json(route, []);
    if (path.endsWith("/tags") && request.method() === "GET") return json(route, []);

    if (path.endsWith("/whatsapp") && request.method() === "GET") {
      return json(route, status(currentRows(), allowlist));
    }

    if (path.endsWith("/whatsapp/chats/members") && request.method() === "POST") {
      const body = request.postDataJSON() as { jid: string };
      seen.push(`members ${body.jid}`);
      const roster = options.members?.(body.jid) ?? {
        state: "unknown",
        count: null,
        fetched_at: null,
        error: null,
        members: [],
      };
      return json(route, roster);
    }

    if (path.endsWith("/whatsapp/chats") && request.method() === "POST") {
      const body = request.postDataJSON() as { number: string; display_name: string | null };
      seen.push(`chats ${body.number}`);
      const added: Chat = {
        id: ID_ADDED,
        display_name: body.number,
        is_group: false,
        phone_numbers: ["15550009999"],
        aliases: [JID_ADDED],
        allowed: true,
        identity_state: "resolved",
        buffered_messages: 0,
        messages: { imported: 0, pending: 0, total: 0 },
        members: {
          state: "not_applicable",
          count: null,
          fetched_at: null,
          error: null,
          members: [],
        },
        backfill: idleBackfill(),
      };
      addedRows.push(added);
      for (const alias of added.aliases) allowlist.add(alias);
      return json(route, status(currentRows(), allowlist));
    }

    if (path.endsWith("/whatsapp/allowlist") && request.method() === "PUT") {
      const body = request.postDataJSON() as { jids: string[] };
      seen.push(`allowlist ${[...body.jids].sort().join(",")}`);
      allowlist.clear();
      for (const jid of body.jids) allowlist.add(jid);
      return json(route, status(currentRows(), allowlist));
    }

    if (path.endsWith("/whatsapp/sync") && request.method() === "POST") {
      seen.push("sync");
      if (options.sync) return json(route, options.sync.body, options.sync.status);
      return json(route, {
        chats_imported: 0,
        chats_skipped: 0,
        notes_created: 0,
        media_skipped: 0,
        allowlist_empty: false,
      });
    }

    if (path.endsWith("/whatsapp/import") && request.method() === "POST") {
      seen.push("import");
      options.onImport?.(seen);
      return json(route, { job_id: "00000000-0000-4000-8000-000000000001" }, 202);
    }

    if (path.endsWith("/whatsapp/backfill/retry") && request.method() === "POST") {
      const body = request.postDataJSON() as { identity?: string; jid?: string };
      seen.push(`backfill-retry ${body.identity ?? body.jid ?? ""}`);
      if (options.retryDelayMs) {
        await new Promise((resolve) => setTimeout(resolve, options.retryDelayMs));
      }
      const refreshed = options.onRetry?.(body, currentRows());
      if (refreshed) return json(route, status(refreshed, allowlist));
      return json(route, status(currentRows(), allowlist));
    }

    return route.fulfill({ status: 404, body: "unexpected request" });
  });

  return seen;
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
    await expect(page.locator('[data-testid="wa-import-result"]')).toContainText("Import started");
    await expect(page.locator('[data-testid="wa-import-result"] [data-job-id]')).toHaveAttribute(
      "data-job-id",
      "00000000-0000-4000-8000-000000000001",
    );

    // Allowlist first, import second: the server refuses an import with nothing picked.
    expect(seen).toEqual([`allowlist ${[JID_DIRECT, JID_GROUP].sort().join(",")}`, "import"]);
  });

  test("rows count distinct messages and note pending work", async ({ page }) => {
    const counted = chats.map((row) =>
      row.id === ID_DIRECT
        ? { ...row, messages: { imported: 4, pending: 2, total: 6 } }
        : { ...row, messages: { imported: 7, pending: 0, total: 7 } },
    );
    await stubApi(page, { rows: () => counted });
    await openPicker(page);

    const direct = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    const directCount = direct.locator('[data-testid="wa-chat-messages"]');
    await expect(directCount).toHaveText("6 messages · 2 pending");
    await expect(directCount).toHaveAttribute("title", "4 imported");
    await expect(direct).not.toContainText("members");

    const group = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_GROUP}"]`);
    const groupCount = group.locator('[data-testid="wa-chat-messages"]');
    await expect(groupCount).toHaveText("7 messages");
    await expect(groupCount).toHaveAttribute("title", "7 imported");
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
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveAttribute("data-identity-id", ID_GROUP);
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

  test("renders one row per identity with numbers, Name ID and an honest unmapped row", async ({ page }) => {
    const rows = [mergedIdentity(), unmappedIdentity()];
    await stubApi(page, { rows: () => rows, allowlist: [] });
    await openPicker(page);

    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(rows.length);
    const merged = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_MERGED}"]`);
    await expect(merged).toContainText("Joel Makori");
    await expect(merged.locator('[data-testid="wa-chat-phones"]')).toHaveText("+1 555 123 4567");
    await expect(merged.locator('[data-testid="wa-chat-name-id"]')).toHaveText("Name ID · 12345");

    const unmapped = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_UNMAPPED}"]`);
    await expect(unmapped).toContainText("Visitor");
    await expect(unmapped.locator('[data-testid="wa-chat-phones"]')).toHaveText("Number unknown");
    await expect(unmapped.locator('[data-testid="wa-chat-name-id"]')).toHaveText("Name ID · 77777");
    await expect(page.locator('[data-testid="wa-chat-row"][data-identity-id="pn:77777"]')).toHaveCount(0);

    const search = page.locator('[data-testid="wa-chat-search"]');
    await search.fill("1555");
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveAttribute("data-identity-id", ID_MERGED);

    await search.fill("12345");
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveAttribute("data-identity-id", ID_MERGED);

    await search.fill("77777");
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveAttribute("data-identity-id", ID_UNMAPPED);
  });

  test("ticking an identity writes every alias and unticking removes them", async ({ page }) => {
    const seen = await stubApi(page, { rows: () => [mergedIdentity()], allowlist: [] });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_MERGED}"]`);
    await expect(row).toHaveAttribute("aria-checked", "false");

    const tickResponse = page.waitForResponse(
      (response) =>
        response.url().endsWith("/whatsapp/allowlist") && response.request().method() === "PUT",
    );
    await row.click();
    const tick = await tickResponse;
    expect((tick.request().postDataJSON() as { jids: string[] }).jids.sort()).toEqual(
      [JID_MERGED_PN, JID_MERGED_LID].sort(),
    );
    const tickStatus = (await tick.json()) as ReturnType<typeof status>;
    expect(tickStatus.chats.find((chat) => chat.id === ID_MERGED)?.allowed).toBe(true);
    await expect(row).toHaveAttribute("aria-checked", "true");

    const untickResponse = page.waitForResponse(
      (response) =>
        response.url().endsWith("/whatsapp/allowlist") && response.request().method() === "PUT",
    );
    await row.click();
    const untick = await untickResponse;
    expect((untick.request().postDataJSON() as { jids: string[] }).jids).toEqual([]);
    const untickStatus = (await untick.json()) as ReturnType<typeof status>;
    expect(untickStatus.chats.find((chat) => chat.id === ID_MERGED)?.allowed).toBe(false);
    await expect(row).toHaveAttribute("aria-checked", "false");

    expect(seen).toEqual([
      `allowlist ${[JID_MERGED_PN, JID_MERGED_LID].sort().join(",")}`,
      "allowlist ",
    ]);
  });

  test("a partially allowlisted identity renders indeterminate and toggle completes it", async ({ page }) => {
    await stubApi(page, {
      rows: () => [mergedIdentity()],
      allowlist: [JID_MERGED_PN],
    });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_MERGED}"]`);
    await expect(row).toHaveAttribute("aria-checked", "mixed");
    await expect(row).toHaveClass(/partial/);
    await expect(row.locator('[data-testid="wa-chat-messages"]')).toBeVisible();

    const responsePromise = page.waitForResponse(
      (response) =>
        response.url().endsWith("/whatsapp/allowlist") && response.request().method() === "PUT",
    );
    await row.click();
    const response = await responsePromise;
    expect((response.request().postDataJSON() as { jids: string[] }).jids.sort()).toEqual(
      [JID_MERGED_PN, JID_MERGED_LID].sort(),
    );
    const returned = (await response.json()) as ReturnType<typeof status>;
    expect(returned.chats.find((chat) => chat.id === ID_MERGED)?.allowed).toBe(true);
    await expect(row).toHaveAttribute("aria-checked", "true");
    await expect(row).not.toHaveClass(/partial/);
  });

  test("adding a chat by number takes the server's payload and ticks the new row", async ({ page }) => {
    const seen = await stubApi(page);
    await openPicker(page);

    // The add route is the only way in for a chat the phone never pushed: the row has to show up
    // without a reload, and it arrives already allowlisted.
    await page.locator('[data-testid="wa-chat-add-input"]').fill("+1 555 000 9999");
    await page.locator('[data-testid="wa-chat-add-submit"]').click();

    await expect(page.locator('[data-testid="wa-chat-row"]')).toHaveCount(3);
    const added = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_ADDED}"]`);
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

  test("a sync failure renders the server's sentence instead of discarding it", async ({ page }) => {
    const seen = await stubApi(page, {
      sync: { status: 503, body: { error: "the bridge is offline" } },
    });
    await openPicker(page);

    await page.locator('[data-testid="wa-chat-sync"]').click();
    await expect(page.locator('[data-testid="wa-chat-sync-error"]')).toContainText(
      "the bridge is offline",
    );
    expect(seen).toEqual(["sync"]);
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
    await expect(page.locator('[data-testid="wa-import-hint"]')).toHaveText("Pick chats first");
    await expect(page.locator('[data-testid="wa-chat-import"]')).toBeDisabled();

    await page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_GROUP}"]`).click();

    await expect(
      page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_GROUP}"]`),
    ).toHaveAttribute("aria-checked", "true");
    await expect(page.locator("#import-summary")).toHaveText("Import 1 conversation");
    await expect(page.locator('[data-testid="wa-chat-import"]')).toBeEnabled();
  });

  test("expanding a group fetches its roster once and renders names, numbers and admins", async ({ page }) => {
    const seen = await stubApi(page, {
      members: () => ({
        state: "ready",
        count: 3,
        fetched_at: "2026-12-20T10:00:00Z",
        error: null,
        members: [
          {
            jid: "12345@lid",
            display_name: "Amina",
            phone_number: "15550001111",
            is_admin: false,
            alias_jids: ["12345@lid", "15550001111@s.whatsapp.net"],
          },
          {
            jid: "15550002222@s.whatsapp.net",
            display_name: null,
            phone_number: null,
            is_admin: false,
            alias_jids: ["15550002222@s.whatsapp.net"],
          },
          {
            jid: "15550003333@s.whatsapp.net",
            display_name: "Chidi",
            phone_number: "15550003333",
            is_admin: true,
            alias_jids: ["15550003333@s.whatsapp.net"],
          },
        ],
      }),
    });
    await openPicker(page);

    const groupRow = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_GROUP}"]`);
    const toggle = groupRow.locator('[data-testid="wa-group-toggle"]');
    await expect(toggle).toHaveAttribute("aria-expanded", "false");
    await expect(page.locator('[data-testid="wa-group-member-count"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="wa-group-members"]')).toHaveCount(0);
    expect(seen).toEqual([]);

    await toggle.click();
    await expect(page.locator('[data-testid="wa-group-members"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-member-row"]')).toHaveCount(3);
    const rows = page.locator('[data-testid="wa-member-row"]');
    await expect(rows.nth(0)).toContainText("Amina");
    await expect(rows.nth(0)).toContainText("+1 555 000 1111");
    await expect(rows.nth(1)).toContainText("Unknown name");
    await expect(rows.nth(1)).toContainText("Number unknown");
    await expect(page.locator('[data-testid="wa-member-admin"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-group-members-count"]')).toHaveText("3 members");
    await expect(page.locator('[data-testid="wa-group-member-count"]')).toHaveText("3 members");
    await expect(groupRow).toHaveAttribute("aria-checked", "false");
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(seen).toEqual([`members ${JID_GROUP}`]);

    // Collapsing and reopening reuses the block already on the page: no second request.
    await toggle.click();
    await expect(page.locator('[data-testid="wa-group-members"]')).toHaveCount(0);
    await toggle.click();
    await expect(page.locator('[data-testid="wa-group-members"]')).toBeVisible();
    expect(seen).toEqual([`members ${JID_GROUP}`]);

    // Direct chats never show a member count or a roster disclosure.
    const directRow = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    await expect(directRow.locator('[data-testid="wa-group-toggle"]')).toHaveCount(0);
    await expect(directRow).not.toContainText("members");
  });

  test("a failed roster shows an error with Retry and recovers on retry", async ({ page }) => {
    let attempts = 0;
    const seen = await stubApi(page, {
      members: () => {
        attempts += 1;
        if (attempts === 1) {
          return {
            state: "error",
            count: null,
            fetched_at: null,
            error: "could not load group members: group lookup offline",
            members: [],
          };
        }
        return {
          state: "ready",
          count: 1,
          fetched_at: "2026-12-20T10:05:00Z",
          error: null,
          members: [
            {
              jid: "15550001111@s.whatsapp.net",
              display_name: "Amina",
              phone_number: "15550001111",
              is_admin: false,
              alias_jids: ["15550001111@s.whatsapp.net"],
            },
          ],
        };
      },
    });
    await openPicker(page);

    const groupRow = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_GROUP}"]`);
    await groupRow.locator('[data-testid="wa-group-toggle"]').click();
    await expect(page.locator('[data-testid="wa-group-members-error"]')).toContainText(
      "group lookup offline",
    );
    await expect(page.locator('[data-testid="wa-group-members-retry"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-group-members-count"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="wa-member-row"]')).toHaveCount(0);

    await page.locator('[data-testid="wa-group-members-retry"]').click();
    await expect(page.locator('[data-testid="wa-member-row"]')).toHaveCount(1);
    await expect(page.locator('[data-testid="wa-group-members-count"]')).toHaveText("1 member");
    await expect(page.locator('[data-testid="wa-group-members-error"]')).toHaveCount(0);
    expect(attempts).toBe(2);
    expect(seen).toEqual([`members ${JID_GROUP}`, `members ${JID_GROUP}`]);
  });

  test("a cached status count shows on the group row before expansion", async ({ page }) => {
    const cached = chats.map((row) =>
      row.is_group
        ? {
            ...row,
            members: {
              state: "ready" as const,
              count: 4,
              fetched_at: "2026-12-20T09:00:00Z",
              error: null,
              members: [],
            },
          }
        : row,
    );
    const seen = await stubApi(page, { rows: () => cached });
    await openPicker(page);

    const groupRow = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_GROUP}"]`);
    await expect(groupRow.locator('[data-testid="wa-group-member-count"]')).toHaveText("4 members");
    await expect(page.locator('[data-testid="wa-group-members"]')).toHaveCount(0);
    expect(seen).toEqual([]);
  });

  // --- Per-chat history backfill (ticket STRD-97) ---------------------------------------

  test("a running backfill shows progress copy, page/added meta, and the track — no percent", async ({
    page,
  }) => {
    const running = [
      backfillChat({ backfill: { state: "running", pages: 3, added: 54, last_error: null } }),
    ];
    await stubApi(page, { rows: () => running });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    const backfill = row.locator('[data-testid="wa-row-backfill"]');
    await expect(backfill).toHaveAttribute("data-state", "running");
    await expect(backfill.locator('[data-testid="wa-backfill-title"]')).toHaveText(
      "Backfilling older messages…",
    );
    await expect(backfill.locator('[data-testid="wa-backfill-meta"]')).toHaveText(
      "Page 3 · 54 added",
    );
    await expect(backfill.locator(".wa-row-backfill-track")).toBeVisible();
    await expect(backfill.locator(".wa-row-backfill-fill")).toBeVisible();
    await expect(backfill).not.toContainText("%");
  });

  test("a queued backfill shows queued copy with the same progress chrome", async ({ page }) => {
    const queued = [
      backfillChat({ backfill: { state: "queued", pages: 0, added: 0, last_error: null } }),
    ];
    await stubApi(page, { rows: () => queued });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    const backfill = row.locator('[data-testid="wa-row-backfill"]');
    await expect(backfill).toHaveAttribute("data-state", "queued");
    await expect(backfill.locator('[data-testid="wa-backfill-title"]')).toHaveText(
      "Queued to backfill older messages…",
    );
    await expect(backfill.locator('[data-testid="wa-backfill-meta"]')).toHaveText(
      "Page 0 · 0 added",
    );
    await expect(backfill.locator(".wa-row-backfill-track")).toBeVisible();
    await expect(backfill).not.toContainText("%");
  });

  test("a completed backfill reports the total added and pages with no progress chrome", async ({
    page,
  }) => {
    const completed = [
      backfillChat({ backfill: { state: "completed", pages: 7, added: 212, last_error: null } }),
    ];
    await stubApi(page, { rows: () => completed });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    const backfill = row.locator('[data-testid="wa-row-backfill"]');
    await expect(backfill).toHaveAttribute("data-state", "completed");
    await expect(backfill.locator('[data-testid="wa-backfill-title"]')).toContainText(
      "History up to date",
    );
    await expect(backfill.locator('[data-testid="wa-backfill-meta"]')).toHaveText(
      "212 added · 7 pages",
    );
    await expect(backfill.locator(".wa-row-backfill-track")).toHaveCount(0);
  });

  test("a paused backfill shows the error, offers Retry, and re-renders the refreshed status", async ({
    page,
  }) => {
    // The component discards the retry POST's own response body and refetches
    // `GET /whatsapp` on success (see `retry_backfill`'s `onchanged.call(())`), so the
    // "refreshed render" has to come from `rows()` returning new data on that later
    // read, not from `onRetry`'s return value alone.
    let currentChats: Chat[] = [
      backfillChat({ backfill: { state: "error", pages: 2, added: 30, last_error: "page timed out" } }),
    ];
    const seen = await stubApi(page, {
      rows: () => currentChats,
      onRetry: (body) => {
        expect(body.identity ?? body.jid).toBe(ID_DIRECT);
        currentChats = [
          backfillChat({ backfill: { state: "completed", pages: 3, added: 60, last_error: null } }),
        ];
        return currentChats;
      },
    });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    const backfill = row.locator('[data-testid="wa-row-backfill"]');
    await expect(backfill).toHaveAttribute("data-state", "error");
    await expect(backfill.locator('[data-testid="wa-backfill-title"]')).toContainText(
      "page timed out",
    );
    await expect(backfill.locator('[data-testid="wa-backfill-note"]')).toHaveText(
      "Older pages kept. Nothing already imported was removed.",
    );
    const retry = backfill.locator('[data-testid="wa-backfill-retry"]');
    await expect(retry).toHaveText("Retry backfill");

    await retry.click();
    await expect(backfill).toHaveAttribute("data-state", "completed", { timeout: 4_000 });
    await expect(backfill.locator('[data-testid="wa-backfill-title"]')).toContainText(
      "History up to date",
    );
    expect(seen).toContain(`backfill-retry ${ID_DIRECT}`);
  });

  test("the retry button disables while the retry request is in flight", async ({ page }) => {
    // Same stale-closure concern as the previous test: `rows()` must return the
    // post-retry state once the component's follow-up GET lands.
    let currentChats: Chat[] = [
      backfillChat({ backfill: { state: "paused", pages: 2, added: 30, last_error: "connection reset" } }),
    ];
    await stubApi(page, {
      rows: () => currentChats,
      retryDelayMs: 500,
      onRetry: () => {
        currentChats = [
          backfillChat({ backfill: { state: "completed", pages: 3, added: 60, last_error: null } }),
        ];
        return currentChats;
      },
    });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    const retry = row.locator('[data-testid="wa-backfill-retry"]');
    await retry.click();
    await expect(retry).toBeDisabled();
    await expect(retry).toHaveText("Retrying…");
    // Once the refreshed (completed) status lands the retry button disappears entirely.
    await expect(retry).toHaveCount(0, { timeout: 4_000 });
  });

  test("a zero-message chat stays listed with the backfill hint and can be picked", async ({
    page,
  }) => {
    const rows = [backfillChat(), zeroMessageIdentity()];
    const seen = await stubApi(page, { rows: () => rows, allowlist: [JID_DIRECT] });
    await openPicker(page);

    const zeroId = "pn:15559990000";
    const zeroRow = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${zeroId}"]`);
    await expect(zeroRow).toBeVisible();
    await expect(zeroRow).toHaveAttribute("aria-checked", "false");
    await expect(zeroRow.locator('[data-testid="wa-backfill-hint"]')).toHaveText(
      "Select this chat to backfill its history",
    );

    // Keyboard, not a pointer click: the row's backfill block carries its own
    // `event.stop_propagation()`, so a click landing on the hint text would never
    // reach the row's own toggle handler. Enter on the focused row is the pattern
    // the suite already trusts for this (see the "narrows the list" test above).
    await zeroRow.focus();
    await zeroRow.press("Enter");
    await expect(zeroRow).toHaveAttribute("aria-checked", "true");
    await expect
      .poll(() =>
        seen.some(
          (entry) => entry.startsWith("allowlist") && entry.includes("15559990000@s.whatsapp.net"),
        ),
      )
      .toBe(true);
  });

  test("an already-allowed zero-message chat stays checked, shows no hint, and unpicks normally", async ({
    page,
  }) => {
    const allowedZero = zeroMessageIdentity({ allowed: true });
    const rows = [backfillChat(), allowedZero];
    const seen = await stubApi(page, {
      rows: () => rows,
      allowlist: [JID_DIRECT, "15559990000@s.whatsapp.net"],
    });
    await openPicker(page);

    const zeroId = "pn:15559990000";
    const zeroRow = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${zeroId}"]`);
    await expect(zeroRow).toHaveAttribute("aria-checked", "true");
    // Allowed zero-message chats skip the "select to backfill" hint (no job to report either).
    await expect(zeroRow.locator('[data-testid="wa-backfill-hint"]')).toHaveCount(0);

    await zeroRow.click();
    await expect(zeroRow).toHaveAttribute("aria-checked", "false");
    await expect
      .poll(() =>
        seen.some((entry) => entry.startsWith("allowlist") && !entry.includes("15559990000")),
      )
      .toBe(true);
  });

  test("a chat with pending messages shows the pending count in its row label", async ({ page }) => {
    const pending = [backfillChat({ messages: { imported: 30, pending: 10, total: 40 } })];
    await stubApi(page, { rows: () => pending });
    await openPicker(page);

    const row = page.locator(`[data-testid="wa-chat-row"][data-identity-id="${ID_DIRECT}"]`);
    await expect(row.locator('[data-testid="wa-chat-messages"]')).toHaveText(
      "40 messages · 10 pending",
    );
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

  test("captures per-chat backfill states at desktop and phone widths", async ({ page }, testInfo) => {
    test.skip(testInfo.project.name !== "desktop-1440", "one capture set, both widths in it");
    const rows = [
      backfillChat({
        backfill: { state: "running", pages: 3, added: 120, last_error: null },
      }),
      backfillChat({
        id: "pn:15550002222",
        display_name: "Mara Lindqvist",
        phone_numbers: ["15550002222"],
        aliases: ["15550002222@s.whatsapp.net"],
        backfill: { state: "completed", pages: 5, added: 210, last_error: null },
      }),
      backfillChat({
        id: "pn:15550003333",
        display_name: "Team Standup",
        is_group: true,
        phone_numbers: [],
        aliases: ["15550003333@g.us"],
        backfill: {
          state: "error",
          pages: 2,
          added: 30,
          last_error: "Could not fetch older messages (timeout)",
        },
      }),
      zeroMessageIdentity(),
    ];
    await stubApi(page, { rows: () => rows });
    await page.setViewportSize({ width: 1440, height: 1000 });
    await openPicker(page);
    await page.screenshot({
      path: "../docs/media/ui/whatsapp-backfill-desktop-1440.png",
      fullPage: true,
    });

    await page.setViewportSize({ width: 390, height: 1400 });
    await page.locator('[data-testid="wa-chat-row"]').first().scrollIntoViewIfNeeded();
    await page.screenshot({
      path: "../docs/media/ui/whatsapp-backfill-mobile-390.png",
      fullPage: true,
    });
  });
});
