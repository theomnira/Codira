// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: December 30, 2026
//
// Functionality:
// - Runs the scripts of `crates/codira/tests/web.rs` in Chromium, Firefox and
//   WebKit, on a module built by `codira build --target web`.
//
// Usage, with Playwright installed where `require` finds it:
//
//   codira build --target web --mode dev      # a package of crossing.code
//   node scripts/web_browsers.cjs target/web crates/codira/tests/web/crossing.mjs
//
// `BROWSERS=chromium,webkit` picks some; `CHROMIUM=<path>` uses that binary.

const http = require("http");
const fs = require("fs");
const path = require("path");
const playwright = require("playwright");

const [built, script] = process.argv.slice(2);
if (!script) {
  console.error("usage: node web_browsers.cjs <directory of app.js> <script.mjs>");
  process.exit(2);
}

const page = `<!doctype html><link rel=icon href="data:,"><script type=module>
globalThis.CODIRA_MODULE = "/app.js";
try { await import("/test.mjs"); } catch (e) { console.log("FAILED " + (e.stack ?? e)); }
console.log("@@done");
</script>`;

const server = http.createServer((request, response) => {
  const name = decodeURIComponent(request.url.split("?")[0]);
  if (name === "/") return response.writeHead(200, { "content-type": "text/html" }).end(page);
  const file = name === "/test.mjs" ? script : path.join(built, path.basename(name));
  fs.readFile(file, (error, content) => {
    if (error) return response.writeHead(404).end();
    const type = file.endsWith(".wasm") ? "application/wasm" : "text/javascript";
    response.writeHead(200, { "content-type": type }).end(content);
  });
});

server.listen(0, "127.0.0.1", async () => {
  let failed = false;
  for (const name of (process.env.BROWSERS ?? "chromium,firefox,webkit").split(",")) {
    const options = name === "chromium" && process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {};
    const browser = await playwright[name].launch(options);
    const tab = await browser.newPage();
    console.log(`== ${name} ${browser.version()}`);
    let finish;
    const finished = new Promise((resolve) => (finish = resolve));
    const fail = (text) => {
      failed = true;
      console.log(text);
    };
    tab.on("console", (message) => {
      const text = message.text();
      if (text === "@@done") finish();
      else if (text.startsWith("FAILED")) fail(text);
      else console.log(text);
    });
    tab.on("pageerror", (error) => {
      fail(String(error));
      finish();
    });
    await tab.goto(`http://127.0.0.1:${server.address().port}/`);
    const late = setTimeout(() => {
      fail("did not finish within two minutes");
      finish();
    }, 120_000);
    await finished;
    clearTimeout(late);
    await browser.close();
  }
  process.exit(failed ? 1 : 0);
});
