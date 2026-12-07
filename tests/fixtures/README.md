# HTML test corpus

Keep maintained HTML fixtures and the assets they use in this directory. Run the reader from the project root with `cargo run --locked -- tests/fixtures/<entry>`. Use a local HTTP server for fixtures that require a web origin.

| Saved HTML | What to check in the terminal |
|---|---|
| `wikipedia/en.wikipedia.org/wiki/Philippines.html` | Use the privacy-edited article for offline QA. Check lead text, inline links, the infobox, images, and resizing. The capture omits the external Wikipedia skin stylesheets. |
| `rtd/sphinx-rtd-theme.readthedocs.io/en/stable/index.html` | Switch between wide and narrow navigation, scroll to the footer, and follow Next. |
| `rtd/sphinx-rtd-theme.readthedocs.io/en/stable/installing.html` | Reach the final paragraph and go Back to the original position on the index. |
| `todomvc-react/index.html` | Exercise a task list implemented for this project using React. Add and edit a task, complete it, filter the list, reload, and clear completed tasks. |

The default Cargo suite uses the [bundled demo](../../src/page.html) and synthetic pages in the Rust tests. The opt-in Wikipedia resize test fetches the live URL. Record whether each result came from a saved capture, a synthetic fixture, or the live site.

## Run the React fixture

From `tests/fixtures/todomvc-react`, run `npm ci`, `npm run build`, then `npm run serve`. Open the localhost URL printed by the server. Use `npm test` for the task-list journey with Playwright Chromium installed, or set `CHROME_BIN` to a local Chromium executable. This app was written for the corpus. The reader currently opens its static shell. Chromium executes the React interactions.

## Capture provenance

The saved pages were captured on 2026-12-06 as HTML with local assets. Git ignores both capture trees. The authored React fixture and test stay trackable. Its installed dependencies and generated bundle are ignored.

- The [documentation index](https://sphinx-rtd-theme.readthedocs.io/en/stable/index.html) and [Installation](https://sphinx-rtd-theme.readthedocs.io/en/stable/installing.html) use the captured Sphinx theme CSS, scripts, fonts, logo, and favicon. The theme project uses the MIT license. Third-party asset licenses vary.
- The [Philippines article](https://en.wikipedia.org/wiki/Philippines) is a local, privacy-edited test derivative. Wikipedia article text is offered under CC BY-SA 4.0 and GFDL. Media have individual licenses. Keep the edited copy separate from live-site results.
