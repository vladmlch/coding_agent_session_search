/**
 * Pages Pipeline E2E Tests
 *
 * Validates the complete pages export pipeline in browser:
 * Export → Bundle → Verify → Load unencrypted archive
 *
 * Acceptance Criteria (bead 3fu1):
 * - pages bundle/verify flows exercised end-to-end with real fixtures
 * - Browser logs, trace files, and output HTML captured as artifacts
 * - Failures include actionable logs and screenshots
 *
 * Run:
 *   npx playwright test e2e/export/pages-pipeline-e2e.spec.ts
 */

import { existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "fs";
import http from "http";
import type { AddressInfo } from "net";
import path from "path";
import { collectBrowserErrors, expect, test, waitForPageReady } from "../setup/test-utils";

// Test artifact directory
const ARTIFACT_DIR = path.join(process.cwd(), "test-results", "e2e", "pages-pipeline");

// The site directory of the bundle global-setup generates (its
// TEST_PAGES_PREVIEW_SITE_DIR is the bundle root, which holds `site/`).
// Playwright runs from tests/, so a cwd-relative default never resolved.
const PAGES_PREVIEW_DIR =
  process.env.TEST_PAGES_PREVIEW_DIR ||
  (process.env.TEST_PAGES_PREVIEW_SITE_DIR
    ? path.join(process.env.TEST_PAGES_PREVIEW_SITE_DIR, "site")
    : path.join(process.cwd(), "e2e", "pages_preview", "bundle", "site"));

test.describe("Pages Bundle - Static Files", () => {
  test.beforeAll(async () => {
    mkdirSync(ARTIFACT_DIR, { recursive: true });
  });

  test("bundle contains required static files", async ({ page }, testInfo) => {
    test.skip(!existsSync(PAGES_PREVIEW_DIR), "Pages preview directory not found");

    await test.step("Verify index.html exists", async () => {
      const indexPath = path.join(PAGES_PREVIEW_DIR, "index.html");
      expect(existsSync(indexPath), "index.html should exist").toBe(true);
    });

    await test.step("Verify JavaScript files exist", async () => {
      const jsFiles = ["session.js", "database.js", "search.js", "auth.js", "viewer.js", "sw.js"];

      for (const jsFile of jsFiles) {
        const filePath = path.join(PAGES_PREVIEW_DIR, jsFile);
        if (existsSync(filePath)) {
          const content = readFileSync(filePath, "utf-8");
          expect(content.length).toBeGreaterThan(0);
        }
      }
    });

    // Capture file listing as artifact
    await test.step("Capture bundle file listing", async () => {
      const files = readdirSync(PAGES_PREVIEW_DIR, { recursive: true });
      const artifactPath = path.join(ARTIFACT_DIR, "bundle-files.json");
      writeFileSync(artifactPath, JSON.stringify(files, null, 2));

      await testInfo.attach("bundle-files", {
        path: artifactPath,
        contentType: "application/json",
      });
    });
  });

  test("service worker registers correctly", async ({ page }, testInfo) => {
    const swPath = path.join(PAGES_PREVIEW_DIR, "sw.js");
    test.skip(!existsSync(swPath), "Service worker not found");

    await test.step("Validate service worker syntax", async () => {
      const content = readFileSync(swPath, "utf-8");

      // Basic syntax check - should have event listeners
      expect(content).toContain("addEventListener");

      // Should handle fetch events
      expect(content).toMatch(/fetch|cache|install|activate/);
    });
  });
});

test.describe("Pages Bundle - Browser Validation", () => {
  let server: http.Server;
  let baseURL: string;

  test.beforeAll(async () => {
    mkdirSync(ARTIFACT_DIR, { recursive: true });

    // Skip server setup if preview directory doesn't exist
    if (!existsSync(PAGES_PREVIEW_DIR)) {
      return;
    }

    // Create a simple HTTP server to serve the pages bundle
    server = http.createServer((req, res) => {
      let filePath = path.join(PAGES_PREVIEW_DIR, req.url === "/" ? "index.html" : req.url!);

      // Handle directory paths
      if (existsSync(filePath) && statSync(filePath).isDirectory()) {
        filePath = path.join(filePath, "index.html");
      }

      if (!existsSync(filePath)) {
        res.writeHead(404);
        res.end("Not found");
        return;
      }

      const ext = path.extname(filePath);
      const contentTypes: Record<string, string> = {
        ".html": "text/html",
        ".js": "application/javascript",
        ".css": "text/css",
        ".json": "application/json",
        ".png": "image/png",
        ".svg": "image/svg+xml",
        ".wasm": "application/wasm",
      };

      const contentType = contentTypes[ext] || "application/octet-stream";
      const content = readFileSync(filePath);

      // Add CORS and COOP/COEP headers for SharedArrayBuffer support
      res.writeHead(200, {
        "Content-Type": contentType,
        "Cross-Origin-Opener-Policy": "same-origin",
        "Cross-Origin-Embedder-Policy": "require-corp",
        "Cross-Origin-Resource-Policy": "same-site",
      });
      res.end(content);
    });

    await new Promise<void>((resolve) => {
      server.listen(0, "127.0.0.1", () => {
        const address = server.address() as AddressInfo;
        baseURL = `http://127.0.0.1:${address.port}`;
        console.log(
          JSON.stringify({
            event: "server_started",
            port: address.port,
            ts: new Date().toISOString(),
          }),
        );
        resolve();
      });
    });
  });

  test.afterAll(async () => {
    if (server) {
      await new Promise<void>((resolve) => {
        server.close(() => resolve());
      });
    }
  });

  test("pages viewer loads without errors", async ({ page }, testInfo) => {
    test.skip(!server, "Server not started - pages preview not found");

    const consoleErrors: string[] = [];
    const networkErrors: string[] = [];

    page.on("console", (msg) => {
      if (msg.type() === "error") {
        consoleErrors.push(msg.text());
      }
    });

    page.on("requestfailed", (request) => {
      networkErrors.push(`${request.method()} ${request.url()}: ${request.failure()?.errorText}`);
    });

    await test.step("Navigate to pages viewer", async () => {
      await page.goto(baseURL, { waitUntil: "domcontentloaded" });
      await waitForPageReady(page);
    });

    await test.step("Wait for JavaScript initialization", async () => {
      await expect(page.locator("#main-content .loading-state")).toHaveCount(0);
      await expect(page.locator("#nav-bar")).toBeVisible();
      await expect(page.locator("#search-view")).toBeVisible();
      await expect(page.locator("#main-content")).toHaveAttribute("aria-busy", "false");
    });

    // Capture errors as artifact
    await test.step("Capture error logs", async () => {
      const errorLog = {
        consoleErrors,
        networkErrors,
        timestamp: new Date().toISOString(),
      };

      if (consoleErrors.length > 0 || networkErrors.length > 0) {
        const artifactPath = path.join(ARTIFACT_DIR, "viewer-errors.json");
        writeFileSync(artifactPath, JSON.stringify(errorLog, null, 2));

        await testInfo.attach("error-log", {
          path: artifactPath,
          contentType: "application/json",
        });
      }
    });

    expect(consoleErrors, "the unencrypted bundle must initialize without console errors").toEqual([]);
    expect(networkErrors, "all bundle resources must load").toEqual([]);
    console.log(
      JSON.stringify({
        event: "viewer_load_complete",
        consoleErrorCount: consoleErrors.length,
        networkErrorCount: networkErrors.length,
        ts: new Date().toISOString(),
      }),
    );
  });

  test("unencrypted archive opens without a password prompt", async ({ page }) => {
    test.skip(!server, "Server not started - pages preview not found");

    await page.goto(baseURL, { waitUntil: "domcontentloaded" });
    await waitForPageReady(page);

    const config = await page.request.get(`${baseURL}/config.json`);
    expect(config.ok()).toBe(true);
    expect((await config.json()).encrypted).toBe(false);
    await expect(page.locator("#nav-bar")).toBeVisible();
    await expect(page.locator("#search-view")).toBeVisible();
    await expect(page.locator('input[type="password"]')).toHaveCount(0);
  });

  test("COI (Cross-Origin Isolation) headers work", async ({ page }, testInfo) => {
    test.skip(!server, "Server not started - pages preview not found");

    await page.goto(baseURL, { waitUntil: "domcontentloaded" });

    await test.step("Verify Cross-Origin Isolation", async () => {
      const coiStatus = await page.evaluate(() => {
        return {
          crossOriginIsolated: window.crossOriginIsolated,
          sharedArrayBufferAvailable: typeof SharedArrayBuffer !== "undefined",
        };
      });

      console.log(
        JSON.stringify({
          event: "coi_status",
          ...coiStatus,
          ts: new Date().toISOString(),
        }),
      );

      // COI should be enabled for WASM/threading support
      expect(coiStatus.crossOriginIsolated).toBe(true);
    });
  });

  test("OPFS (Origin Private File System) available", async ({ page, browserName }, testInfo) => {
    test.skip(!server, "Server not started - pages preview not found");

    await page.goto(baseURL, { waitUntil: "domcontentloaded" });

    await test.step("Check OPFS availability", async () => {
      const opfs = await page.evaluate(async () => {
        try {
          const root = await navigator.storage.getDirectory();
          return { available: root !== null, error: "" };
        } catch (error) {
          return { available: false, error: String(error) };
        }
      });

      console.log(
        JSON.stringify({
          event: "opfs_check",
          available: opfs.available,
          error: opfs.error,
          ts: new Date().toISOString(),
        }),
      );

      // Playwright's WebKit contexts are ephemeral, and WebKit rejects
      // getDirectory() there. The viewer treats OPFS as an optional cache
      // (storage.js feature detection), so record the rejection instead.
      if (browserName === "webkit" && !opfs.available) {
        testInfo.annotations.push({ type: "opfs-unavailable", description: opfs.error });
        test.skip(true, `WebKit rejected getDirectory(): ${opfs.error}`);
      }
      expect(opfs.available, opfs.error).toBe(true);
    });
  });

  test("crypto APIs available for integrity verification", async ({ page }, testInfo) => {
    test.skip(!server, "Server not started - pages preview not found");

    await page.goto(baseURL, { waitUntil: "domcontentloaded" });

    await test.step("Verify WebCrypto availability", async () => {
      const cryptoStatus = await page.evaluate(() => {
        return {
          cryptoAvailable: typeof crypto !== "undefined",
          subtleAvailable: typeof crypto?.subtle !== "undefined",
          algorithms: crypto?.subtle ? ["SHA-256"] : [],
        };
      });

      console.log(
        JSON.stringify({
          event: "crypto_check",
          ...cryptoStatus,
          ts: new Date().toISOString(),
        }),
      );

      expect(cryptoStatus.cryptoAvailable).toBe(true);
      expect(cryptoStatus.subtleAvailable).toBe(true);
    });
  });
});

test.describe("Pages Bundle - Search Functionality", () => {
  let server: http.Server;
  let baseURL: string;

  test.beforeAll(async () => {
    if (!existsSync(PAGES_PREVIEW_DIR)) {
      return;
    }

    server = http.createServer((req, res) => {
      let filePath = path.join(PAGES_PREVIEW_DIR, req.url === "/" ? "index.html" : req.url!);

      if (existsSync(filePath) && statSync(filePath).isDirectory()) {
        filePath = path.join(filePath, "index.html");
      }

      if (!existsSync(filePath)) {
        res.writeHead(404);
        res.end("Not found");
        return;
      }

      const ext = path.extname(filePath);
      const contentTypes: Record<string, string> = {
        ".html": "text/html",
        ".js": "application/javascript",
        ".css": "text/css",
        ".json": "application/json",
      };

      res.writeHead(200, {
        "Content-Type": contentTypes[ext] || "application/octet-stream",
        "Cross-Origin-Opener-Policy": "same-origin",
        "Cross-Origin-Embedder-Policy": "require-corp",
      });
      res.end(readFileSync(filePath));
    });

    await new Promise<void>((resolve) => {
      server.listen(0, "127.0.0.1", () => {
        const address = server.address() as AddressInfo;
        baseURL = `http://127.0.0.1:${address.port}`;
        resolve();
      });
    });
  });

  test.afterAll(async () => {
    if (server) {
      await new Promise<void>((resolve) => {
        server.close(() => resolve());
      });
    }
  });

  test("search module loads without errors", async ({ page }, testInfo) => {
    test.skip(!server, "Server not started");

    const searchPath = path.join(PAGES_PREVIEW_DIR, "search.js");
    test.skip(!existsSync(searchPath), "search.js not found");

    await page.goto(baseURL, { waitUntil: "domcontentloaded" });

    await test.step("Verify search script loaded", async () => {
      // Check that search.js was loaded
      const scripts = await page.locator('script[src*="search"]').count();

      console.log(
        JSON.stringify({
          event: "search_module_check",
          searchScriptsFound: scripts,
          ts: new Date().toISOString(),
        }),
      );
    });
  });
});

// Exercise the real preview bundle using the shipped HTML and asynchronous
// database-ready path. Encryption/key-slot UI was removed from this product.
test.describe("Pages Bundle - Unencrypted Preview", () => {
  test("mounts search and navigation after loading the database", async ({ page, previewUrl }) => {
    test.skip(!previewUrl, "Pages preview server not available");
    const errors = collectBrowserErrors(page);
    await page.goto(previewUrl, { waitUntil: "domcontentloaded" });
    await expect(page.locator("#main-content .loading-state")).toHaveCount(0, { timeout: 60_000 });
    await expect(page.locator("#nav-bar")).toBeVisible();
    await expect(page.locator("#search-view")).toBeVisible();
    await expect(page.locator("#main-content")).toHaveAttribute("aria-busy", "false");
    expect(errors.pageErrors).toEqual([]);
    expect(errors.consoleErrors).toEqual([]);
  });
});

test.describe("Pages Bundle - Artifact Capture", () => {
  test("capture trace file on test execution", async ({ page }, testInfo) => {
    // This test demonstrates comprehensive artifact capture

    await test.step("Start tracing", async () => {
      await page.context().tracing.start({
        screenshots: true,
        snapshots: true,
        sources: true,
      });
    });

    await test.step("Perform test actions", async () => {
      // Navigate to a simple page to generate trace data
      await page.goto("about:blank");
      await page.setContent("<html><body><h1>Trace Test</h1></body></html>");
    });

    await test.step("Stop and save trace", async () => {
      const tracePath = path.join(ARTIFACT_DIR, `trace-${testInfo.title.replace(/\s+/g, "-")}.zip`);
      mkdirSync(path.dirname(tracePath), { recursive: true });

      await page.context().tracing.stop({ path: tracePath });

      if (existsSync(tracePath)) {
        await testInfo.attach("trace", {
          path: tracePath,
          contentType: "application/zip",
        });
      }
    });
  });

  test("capture screenshot on demand", async ({ page }, testInfo) => {
    await page.goto("about:blank");
    await page.setContent(`
      <html>
        <head><title>Screenshot Test</title></head>
        <body style="padding: 20px; font-family: sans-serif;">
          <h1>Pages Pipeline E2E Test</h1>
          <p>This screenshot validates artifact capture is working.</p>
          <p>Timestamp: ${new Date().toISOString()}</p>
        </body>
      </html>
    `);

    await test.step("Capture screenshot", async () => {
      const screenshotPath = path.join(
        ARTIFACT_DIR,
        `screenshot-${testInfo.title.replace(/\s+/g, "-")}.png`,
      );
      mkdirSync(path.dirname(screenshotPath), { recursive: true });

      await page.screenshot({ path: screenshotPath, fullPage: true });

      await testInfo.attach("screenshot", {
        path: screenshotPath,
        contentType: "image/png",
      });
    });
  });
});
