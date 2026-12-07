# HTML test corpus

| Local page | Contents |
|---|---|
| [Philippines](wikipedia/en.wikipedia.org/wiki/Philippines.html) | A Wikipedia article with a lead, infobox, images, and citations. Local copies of the Vector skin and site stylesheets provide the offline layout. Personal identifiers found during review appear as `[redacted]`. |
| [Sphinx theme documentation](rtd/sphinx-rtd-theme.readthedocs.io/en/stable/index.html) | A responsive sidebar and a footer with a Next link to the local [Installation page](rtd/sphinx-rtd-theme.readthedocs.io/en/stable/installing.html). |
| [React task list](todomvc-react/index.html) | An original app with editing, completion filters, and tasks that persist across reloads. Chromium runs the app. The terminal reader currently displays its static shell. |
| [Local chat](chat/index.html) | Two clients exchange messages over WebSocket. A scrollable message list and a Leave chat link exercise delivery and disconnect. Chromium runs the chat; the terminal reader currently displays its initial connection state. |
| [Progressive article](progressive-loading/server.mjs) | A loopback server holds the HTML tail, stylesheet, or image independently. The Chromium test records when the page first paints and whether its early link works. |

## Opening a saved page

From the repository root:

```sh
cargo run --locked -- tests/fixtures/wikipedia/en.wikipedia.org/wiki/Philippines.html
```

The default Cargo suite uses the [bundled demo](../../src/page.html) and small HTML snippets embedded in the Rust tests. The opt-in Wikipedia resize test loads the live article.

## Running the React fixture

```sh
cd tests/fixtures/todomvc-react
npm ci
npm run build
npm run serve
```

The server prints its local URL. The browser test runs with `npm test` and uses Playwright Chromium or the executable specified by `CHROME_BIN`.

## Running the chat fixture

```sh
cd tests/fixtures/chat
npm ci
npm run serve
```

The server listens on loopback and prints its URL. Opening that URL in two browser windows connects both clients. The Chromium acceptance test runs with `npm test` and also accepts `CHROME_BIN`.

## Checking progressive loading

The fixture uses the Playwright installation from the React task list. From the repository root, the following command checks a 127×39 reader’s document viewport.

```sh
PROGRESSIVE_VIEWPORT_WIDTH=1008 PROGRESSIVE_VIEWPORT_HEIGHT=760 node --test tests/fixtures/progressive-loading/test/progressive-loading.test.mjs
```

The test starts and closes its own loopback server. It prints the path to its timing observations and captures.

## Sources

The [Sphinx documentation](https://sphinx-rtd-theme.readthedocs.io/en/stable/index.html) and [Philippines article](https://en.wikipedia.org/wiki/Philippines) were captured on 2026-12-06. The Sphinx theme uses the MIT license. Its third-party assets have their own licenses. Wikipedia article text is available under CC BY-SA 4.0 and GFDL. Media licenses vary by file.
