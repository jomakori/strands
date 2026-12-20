import { expect, test, type Page, type Route } from "@playwright/test";

import { PROFILE, signedIn } from "../support/session";
import { awaitSplashGone } from "../support/splash";

// T6: the dialog is driven entirely by the job endpoint. The spec owns the
// job's progress so it can prove polling, minimization, navigation, reload,
// terminal stop and cancel without a real bridge or database.

const JOB_ID = "00000000-0000-4000-8000-000000000001";
const STORAGE_KEY = "strands.whatsapp.import.job";
const JID_DIRECT = "15550001111@s.whatsapp.net";
const ID_DIRECT = "pn:15550001111";

type JobStatus = "importing" | "needs_attention" | "done" | "cancelled";
type PhaseName = "connect" | "import" | "summarize";
type PhaseState = "pending" | "running" | "completed" | "failed" | "cancelled";

type Job = {
  id: string;
  connector: string;
  container: string | null;
  imported: number;
  notes_imported: number;
  notes_media_skipped: number;
  percent: number;
  status: JobStatus;
  phases: { phase: PhaseName; state: PhaseState; done: number; total: number }[];
  issues: { level: "warn" | "error"; message: string; item_key: string | null; resolved: boolean }[];
};

const CHAT = {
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
};

const LINKED = {
  state: { state: "linked" },
  disclosure: "Messages stay on your machine.",
  allowlist: [JID_DIRECT],
  chats: [CHAT],
  last_sync_at: "2026-11-15T12:00:00Z",
  last_error: null,
  enrichment: { pending: 0, running: false },
};

function liveJob(): Job {
  return {
    id: JOB_ID,
    connector: "whatsapp",
    container: null,
    imported: 4,
    notes_imported: 32,
    notes_media_skipped: 2,
    percent: 62,
    status: "importing",
    phases: [
      { phase: "connect", state: "completed", done: 1, total: 1 },
      { phase: "import", state: "running", done: 4, total: 9 },
      { phase: "summarize", state: "pending", done: 0, total: 0 },
    ],
    issues: [
      {
        level: "error",
        message: "Joel Makori: could not write chat (database timeout)",
        item_key: "pn:15550002222",
        resolved: false,
      },
      {
        level: "warn",
        message: "AI classification unavailable for 12 messages — filed under Inbox",
        item_key: null,
        resolved: false,
      },
    ],
  };
}

function progressJob(): Job {
  return {
    ...liveJob(),
    imported: 6,
    notes_imported: 45,
    percent: 78,
    phases: [
      { phase: "connect", state: "completed", done: 1, total: 1 },
      { phase: "import", state: "running", done: 6, total: 9 },
      { phase: "summarize", state: "pending", done: 0, total: 0 },
    ],
  };
}

function emptyJob(): Job {
  return {
    ...liveJob(),
    imported: 0,
    notes_imported: 0,
    notes_media_skipped: 0,
    percent: 100,
    status: "done",
    phases: [
      { phase: "connect", state: "completed", done: 1, total: 1 },
      { phase: "import", state: "completed", done: 0, total: 0 },
      { phase: "summarize", state: "completed", done: 0, total: 0 },
    ],
    issues: [],
  };
}

function doneJob(): Job {
  return {
    ...liveJob(),
    imported: 9,
    notes_imported: 47,
    notes_media_skipped: 3,
    percent: 100,
    status: "done",
    phases: [
      { phase: "connect", state: "completed", done: 1, total: 1 },
      { phase: "import", state: "completed", done: 9, total: 9 },
      { phase: "summarize", state: "completed", done: 47, total: 47 },
    ],
    issues: [
      {
        level: "warn",
        message: "AI classification unavailable for 12 messages — filed under Inbox",
        item_key: null,
        resolved: false,
      },
    ],
  };
}

function cancelledJob(): Job {
  return {
    ...liveJob(),
    status: "cancelled",
    percent: 40,
    phases: [
      { phase: "connect", state: "completed", done: 1, total: 1 },
      { phase: "import", state: "cancelled", done: 4, total: 9 },
      { phase: "summarize", state: "pending", done: 0, total: 0 },
    ],
  };
}

function json(route: Route, body: unknown, statusCode = 200) {
  return route.fulfill({
    status: statusCode,
    contentType: "application/json",
    body: JSON.stringify(body),
  });
}

async function stubApi(page: Page) {
  let current: Job | null = null;
  let latestCalls = 0;
  let cancelCalls = 0;
  const polls: number[] = [];

  await page.route("**/api/v1/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;

    if (path.endsWith("/me")) return json(route, PROFILE);
    if (path.endsWith("/categories")) return json(route, []);
    if (path.endsWith("/tags") && request.method() === "GET") return json(route, []);
    if (path.endsWith("/connectors") && request.method() === "GET") return json(route, []);

    if (path.endsWith("/whatsapp") && request.method() === "GET") {
      return json(route, LINKED);
    }
    if (path.endsWith("/whatsapp/allowlist") && request.method() === "PUT") {
      return json(route, LINKED);
    }
    if (path.endsWith("/whatsapp/import") && request.method() === "POST") {
      current = liveJob();
      return json(route, { job_id: JOB_ID }, 202);
    }
    if (
      path.endsWith("/connectors/whatsapp/jobs/latest") &&
      request.method() === "GET"
    ) {
      latestCalls += 1;
      if (!current) return json(route, { error: "no import job" }, 404);
      return json(route, current);
    }
    if (
      path.endsWith(`/connectors/whatsapp/jobs/${JOB_ID}/cancel`) &&
      request.method() === "POST"
    ) {
      cancelCalls += 1;
      current = cancelledJob();
      return json(route, current);
    }
    if (
      path.endsWith(`/connectors/whatsapp/jobs/${JOB_ID}`) &&
      request.method() === "GET"
    ) {
      polls.push(Date.now());
      return json(route, current ?? liveJob());
    }

    return route.fulfill({ status: 404, body: "unexpected request" });
  });

  return {
    setJob(job: Job) {
      current = job;
    },
    polls,
    latestCalls: () => latestCalls,
    cancelCalls: () => cancelCalls,
  };
}

async function openPicker(page: Page) {
  await page.goto("/connectors/whatsapp/import");
  await expect(page.locator('[data-testid="whatsapp-import-pick"]')).toBeVisible();
  await awaitSplashGone(page);
}

async function startImport(page: Page) {
  await page.locator('[data-testid="wa-chat-import"]').click();
  await expect(page.locator('[data-testid="wa-import-dialog"]')).toBeVisible();
}

test.use({ storageState: signedIn });

test.describe("WhatsApp import progress", () => {
  test("shows live phases and issues, minimizes to a pill, survives navigation, and finishes", async ({
    page,
  }) => {
    const api = await stubApi(page);
    await openPicker(page);
    await startImport(page);

    const dialog = page.locator('[data-testid="wa-import-dialog"]');
    await expect(dialog).toContainText("Importing WhatsApp chats");
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Importing");

    await expect(page.locator('[data-testid="wa-import-phase"]')).toHaveCount(3);
    const connectPhase = page.locator(
      '[data-testid="wa-import-phase"][data-phase="connect"]',
    );
    const importPhase = page.locator(
      '[data-testid="wa-import-phase"][data-phase="import"]',
    );
    const summarizePhase = page.locator(
      '[data-testid="wa-import-phase"][data-phase="summarize"]',
    );
    await expect(connectPhase).toContainText("Connect & sync");
    await expect(connectPhase).toContainText("Done");
    await expect(importPhase).toContainText("Import chats");
    await expect(importPhase).toContainText("Current");
    await expect(importPhase).toContainText("4 / 9");
    await expect(summarizePhase).toContainText("AI enhance & finalize");
    await expect(summarizePhase).toContainText("Pending");
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText(
      "Phase 2 of 3 · Import chats · 4 / 9",
    );

    const issues = page.locator('[data-testid="wa-import-issues"]');
    await expect(issues).toBeVisible();
    await expect(issues.locator('[data-testid="wa-import-issue"][data-level="error"]')).toContainText(
      "Joel Makori: could not write chat",
    );
    await expect(issues.locator('[data-testid="wa-import-issue"][data-level="warn"]')).toContainText(
      "filed under Inbox",
    );

    // A second poll proves the cadence is about one second, not a tight loop.
    await expect.poll(() => api.polls.length, { timeout: 4_000 }).toBeGreaterThanOrEqual(2);
    expect(api.polls[1] - api.polls[0]).toBeGreaterThanOrEqual(900);

    // A later poll advances the same job without losing the dialog.
    api.setJob(progressJob());
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText(
      "6 / 9",
      { timeout: 4_000 },
    );
    await expect(importPhase).toContainText("6 / 9");

    await page.locator('[data-testid="wa-import-minimize"]').click();
    await expect(dialog).toHaveCount(0);
    const pill = page.locator('[data-testid="wa-import-pill"]');
    await expect(pill).toBeVisible();
    await expect(pill).toContainText("78% · Importing");

    const stored = await page.evaluate((key) => localStorage.getItem(key), STORAGE_KEY);
    expect(JSON.parse(stored ?? "null")).toEqual({ job_id: JOB_ID, minimized: true });

    // Changing routes keeps the job and the pill in place.
    await page.locator("a.back-link").click();
    await expect(page).toHaveURL(/\/settings$/);
    await expect(pill).toBeVisible();

    // Reload restores from /jobs/latest and remembers the minimized state.
    await page.reload();
    await expect(pill).toBeVisible();
    expect(api.latestCalls()).toBeGreaterThanOrEqual(2);

    await pill.click();
    await expect(dialog).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText(
      "Phase 2 of 3 · Import chats · 6 / 9",
    );

    api.setJob(doneJob());
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible({
      timeout: 4_000,
    });
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Done");
    await expect(page.locator('[data-testid="wa-import-phase"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="wa-import-imported"]')).toHaveText("9");
    await expect(page.locator('[data-testid="wa-import-notes"]')).toHaveText("47");
    await expect(page.locator('[data-testid="wa-import-media-skipped"]')).toHaveText("3");
    await expect(page.locator('[data-testid="wa-import-issue-count"]')).toHaveText("1");

    // Terminal jobs stop polling.
    const atTerminal = api.polls.length;
    await page.waitForTimeout(2_200);
    expect(api.polls.length).toBe(atTerminal);
  });

  test("a minimized active job restores from latest and can be cancelled", async ({ page }) => {
    const api = await stubApi(page);
    await openPicker(page);
    await startImport(page);
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText(
      "Import chats",
      { timeout: 4_000 },
    );

    await page.locator('[data-testid="wa-import-minimize"]').click();
    const pill = page.locator('[data-testid="wa-import-pill"]');
    await expect(pill).toBeVisible();

    await page.reload();
    await expect(pill).toBeVisible();
    expect(api.latestCalls()).toBeGreaterThanOrEqual(2);

    await pill.click();
    const dialog = page.locator('[data-testid="wa-import-dialog"]');
    await expect(dialog).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Importing");

    await page.locator('[data-testid="wa-import-cancel"]').click();
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Cancelled");
    await expect(page.locator('[data-testid="wa-import-report"]')).toContainText(
      "Chats already imported were kept.",
    );
    await expect(page.locator('[data-testid="wa-import-imported"]')).toHaveText("4");
    expect(api.cancelCalls()).toBe(1);

    const atTerminal = api.polls.length;
    await page.waitForTimeout(2_200);
    expect(api.polls.length).toBe(atTerminal);
  });

  test("a hidden tab stops polling and resumes when visible", async ({ page }) => {
    const api = await stubApi(page);
    await openPicker(page);
    await startImport(page);
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText(
      "Phase 2 of 3",
      { timeout: 4_000 },
    );

    await page.evaluate(() => {
      Object.defineProperty(document, "hidden", {
        configurable: true,
        get: () => true,
      });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await page.waitForTimeout(1_200);
    const whileHidden = api.polls.length;
    await page.waitForTimeout(2_200);
    expect(api.polls.length).toBe(whileHidden);

    await page.evaluate(() => {
      Object.defineProperty(document, "hidden", {
        configurable: true,
        get: () => false,
      });
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await expect.poll(() => api.polls.length, { timeout: 2_500 }).toBeGreaterThan(whileHidden);
  });

  test("a finished job restores on reload until dismissed", async ({ page }) => {
    const api = await stubApi(page);
    await openPicker(page);
    await startImport(page);
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText(
      "Phase 2 of 3",
      { timeout: 4_000 },
    );

    api.setJob(doneJob());
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible({
      timeout: 4_000,
    });

    await page.reload();
    const dialog = page.locator('[data-testid="wa-import-dialog"]');
    await expect(dialog).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-imported"]')).toHaveText("9");
    expect(api.latestCalls()).toBeGreaterThanOrEqual(2);

    await page.locator('[data-testid="wa-import-dismiss"]').click();
    await expect(dialog).toHaveCount(0);
    const afterDismiss = await page.evaluate(
      (key) => localStorage.getItem(key),
      STORAGE_KEY,
    );
    expect(JSON.parse(afterDismiss ?? "null")).toEqual({
      job_id: JOB_ID,
      minimized: false,
      dismissed: true,
    });

    await page.reload();
    await expect(page.locator('[data-testid="wa-import-dialog"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="wa-import-pill"]')).toHaveCount(0);
  });

  test("a terminal latest job shows completion with no stored record", async ({
    page,
  }) => {
    const api = await stubApi(page);
    await openPicker(page);
    api.setJob(doneJob());
    await page.evaluate((key) => localStorage.removeItem(key), STORAGE_KEY);

    await page.reload();
    const dialog = page.locator('[data-testid="wa-import-dialog"]');
    await expect(dialog).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Done");
    await expect(page.locator('[data-testid="wa-import-imported"]')).toHaveText("9");
    expect(api.latestCalls()).toBeGreaterThanOrEqual(2);
  });

  test("a terminal latest job ignores another chat's minimized record", async ({
    page,
  }) => {
    const api = await stubApi(page);
    await openPicker(page);
    api.setJob(doneJob());
    await page.evaluate(
      ({ key, value }) => localStorage.setItem(key, value),
      {
        key: STORAGE_KEY,
        value: JSON.stringify({
          job_id: "00000000-0000-4000-8000-000000000009",
          minimized: true,
        }),
      },
    );

    await page.reload();
    const dialog = page.locator('[data-testid="wa-import-dialog"]');
    await expect(dialog).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible();
    await expect(page.locator('[data-testid="wa-import-pill"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Done");
  });

  test("a done job with no buffered messages says nothing new was imported", async ({
    page,
  }) => {
    const api = await stubApi(page);
    await openPicker(page);
    await startImport(page);
    api.setJob(emptyJob());

    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible({
      timeout: 4_000,
    });
    await expect(page.locator('[data-testid="wa-import-status"]')).toHaveText("Done");
    await expect(page.locator('[data-testid="wa-import-empty"]')).toHaveText(
      "0 chats imported · nothing new to import",
    );
    await expect(page.locator('[data-testid="wa-import-imported"]')).toHaveText("0");
    await expect(page.locator('[data-testid="wa-import-notes"]')).toHaveText("0");
    await expect(page.locator('[data-testid="wa-import-media-skipped"]')).toHaveText("0");
    await expect(page.locator('[data-testid="wa-import-issue-count"]')).toHaveText("0");
  });

  test("captures the import dialog at desktop and phone widths", async ({ page }, testInfo) => {
    test.skip(testInfo.project.name !== "desktop-1440", "one capture set, both widths in it");
    const api = await stubApi(page);
    await page.setViewportSize({ width: 1440, height: 1000 });
    await openPicker(page);
    await startImport(page);
    await expect(page.locator('[data-testid="wa-import-current"]')).toContainText("Phase 2 of 3", {
      timeout: 4_000,
    });
    await page.screenshot({ path: "captures/whatsapp-import-progress.png", fullPage: true });

    api.setJob(doneJob());
    await expect(page.locator('[data-testid="wa-import-report"]')).toBeVisible({ timeout: 4_000 });
    await page.setViewportSize({ width: 360, height: 800 });
    await page.screenshot({
      path: "captures/whatsapp-import-progress-mobile.png",
      fullPage: true,
    });
  });
});
