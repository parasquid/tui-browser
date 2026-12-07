import assert from "node:assert/strict";
import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { chromium } from "playwright";

const fixtureDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const mimeTypes = {
  ".css": "text/css; charset=utf-8",
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
};

test("offline task list supports add, edit, completion, filters, delete, clear, and reload", async () => {
  const server = createServer(async (request, response) => {
    const pathname = new URL(request.url ?? "/", "http://127.0.0.1").pathname;
    const relativePath = pathname === "/" ? "index.html" : pathname.slice(1);
    const filePath = path.resolve(fixtureDir, relativePath);
    if (!filePath.startsWith(`${fixtureDir}${path.sep}`)) {
      response.writeHead(403).end();
      return;
    }

    try {
      const body = await readFile(filePath);
      response.writeHead(200, {
        "content-type": mimeTypes[path.extname(filePath)] ?? "application/octet-stream",
      }).end(body);
    } catch {
      response.writeHead(404).end("Not found");
    }
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const browser = await chromium.launch({
    headless: true,
    ...(process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : {}),
  });

  try {
    const page = await browser.newPage();
    const externalRequests = [];
    page.on("request", (request) => {
      if (!request.url().startsWith(`http://127.0.0.1:${port}/`)) {
        externalRequests.push(request.url());
      }
    });
    const pageResponse = await page.goto(`http://127.0.0.1:${port}/`);
    assert.equal(pageResponse?.status(), 200);
    await page.evaluate(() => localStorage.clear());
    await page.reload();

    assert.equal(await page.title(), "Task List");
    assert.equal(await page.getByRole("heading", { name: "Tasks" }).count(), 1);
    assert.equal(await page.getByText("A little more focus", { exact: true }).count(), 0);
    assert.equal(await page.getByText("Keep the next useful thing close at hand.", { exact: true }).count(), 0);
    assert.equal(
      await page.locator(".task-card").evaluate((element) => getComputedStyle(element).borderTopLeftRadius),
      "18px",
    );

    const newTask = page.getByRole("textbox", { name: "New task" });
    await newTask.fill("Write docs");
    await newTask.press("Enter");
    await newTask.fill("Review PR");
    await newTask.press("Enter");
    assert.equal(await page.getByRole("listitem").count(), 2);

    await page.getByRole("checkbox", { name: "Complete: Write docs" }).check();
    await page.getByRole("button", { name: "Edit task: Review PR" }).click();
    const editor = page.getByRole("textbox", { name: "Edit task: Review PR" });
    await editor.fill("Review docs");
    await editor.press("Enter");

    await page.getByRole("button", { name: "Completed", exact: true }).click();
    assert.deepEqual(await page.locator("[data-task-title]").allTextContents(), ["Write docs"]);
    await page.getByRole("button", { name: "Active" }).click();
    assert.deepEqual(await page.locator("[data-task-title]").allTextContents(), ["Review docs"]);
    await page.getByRole("button", { name: "All" }).click();
    assert.equal(await page.getByRole("listitem").count(), 2);

    await page.getByRole("button", { name: "Clear completed" }).click();
    assert.deepEqual(await page.locator("[data-task-title]").allTextContents(), ["Review docs"]);

    await newTask.fill("Archive notes");
    await newTask.press("Enter");
    await page.getByRole("button", { name: "Delete task: Archive notes" }).click();
    assert.deepEqual(await page.locator("[data-task-title]").allTextContents(), ["Review docs"]);

    await page.reload();
    assert.deepEqual(await page.locator("[data-task-title]").allTextContents(), ["Review docs"]);
    assert.deepEqual(externalRequests, []);
  } finally {
    await browser.close();
    await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
  }
});
