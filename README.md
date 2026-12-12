# Rust terminal browser

Open a live article or a saved HTML page in an interactive terminal:

```sh
cargo run --locked -- https://sphinx-rtd-theme.readthedocs.io/en/stable/index.html
cargo run --locked -- https://en.wikipedia.org/wiki/Philippines
cargo run --locked -- /path/to/saved/index.html
```

Live URLs use the system `curl`. For offline reading, keep the saved page's stylesheets, images, and linked pages in their original relative locations. Use the wheel, arrows, or Page Up/Page Down to scroll. Click a link or use Tab and Enter. Press **b** for back, **f** for forward, **r** to reload, and **q** to quit. Saved pages and supported HTTP pages can run classic page scripts through the V8 DOM bridge; browser API coverage is partial.

HTTP cookies last for the browser process and are used on top-level HTTP navigations and same-origin form POSTs. A POST redirected away from its initiating origin continues with its original redirect and body behavior, but sends no cookies to the other origin. HTTP subresources and external scripts are fetched without cookies. Reqwest handles cookie path, expiry, Secure, and HttpOnly attributes; each response host has a separate jar, so Domain cookies are not shared with sibling hosts. The default jar does not validate public suffixes. SameSite policy, a JavaScript `document.cookie` bridge, and disk persistence are not implemented.

Run the bundled interactive demo with no arguments:

```sh
cargo run --locked
```

Start at about 147 columns by 33 rows. Click the button in the article, or press Tab and Enter. The page's handler replaces a paragraph in the live document. Narrow the terminal to 95 columns or fewer to stack the sidebar below the article. Scroll with the wheel or arrow keys. Press **q** or **Esc** to quit.

Run the offline browser showcase:

```sh
cargo run --locked -- tests/fixtures/forms-kitchen-sink.html
```

The page is indexed by Reading, Forms, JavaScript, Linked page, and HTTP option. It demonstrates headings and inline styles, lists, a float, a table, local raster and SVG images, fragment and cross-page links, form controls, a disclosure, a dialog, a popover, and supported script mutations/timers. The linked page has more content for scrolling and browser history.

Use Tab or Shift+Tab to move through controls and links. Press Space to toggle checkboxes or radio buttons; press Enter or Space to open the select, use Up/Down to move through options, then press Enter to choose one. The Name, Email, and Accept terms controls are required. By default Name is filled, Email is blank, and Accept terms is unchecked: submit once to focus Email, enter `not-an-email` and submit to see the email type error, replace it with `ada@example.test` and submit to focus Accept terms, then check that box and submit the same-page GET. The masked password field has no form name, so its value is not submitted.

The JavaScript submit example is separate from native constraint validation: it uses `novalidate`, calls `preventDefault()`, and writes its own result into the page. `setCustomValidity()`, `checkValidity()`, and the full Constraint Validation API are not implemented.

For the optional HTTP POST and progressive-response examples, start the dependency-free loopback server in one terminal:

```sh
mise exec -- node tests/fixtures/forms-kitchen-sink/server.mjs
```

Then open the printed local address in another terminal browser:

```sh
cargo run --locked -- http://127.0.0.1:4173/
```

The server binds to loopback only. It serves the same local assets, receives a bounded form POST, and streams a short response in two chunks. Set `PORT` to use another port; the page derives its POST and stream links from the opened local address.

### Inline video

Follow **Video** in the kitchen sink. Press **v** to play or pause and **Shift+R** to replay. The silent [VP9 test pattern](tests/fixtures/forms-kitchen-sink/VIDEO_FIXTURE.md) uses colored character cells and works over SSH and tmux. Playback uses linked Rust code. You don't need FFmpeg to run the browser.

With the loopback server running, open [progressive](http://127.0.0.1:4173/?media=progressive#kitchen-video) or [chunked](http://127.0.0.1:4173/?media=chunked#kitchen-video) and press **v** promptly to see the deliberate stall and automatic recovery. On [seekable byte ranges](http://127.0.0.1:4173/?media=range#kitchen-video), press **v** then **Right** within the first few seconds. **Left** and **Right** move five seconds when the player shows ±5s. The [sequential example](http://127.0.0.1:4173/?media=sequential#kitchen-video) has no seeking. Start the server with `MEDIA_TIMING=1` to see response offsets and status codes.

This version handles one inline WebM/VP9 video at a time, up to 1920×1080, 8-bit 4:2:0. Sources are confined to the local page directory or the same loopback origin (32 MiB HTTP limit). Audio, MP4, AV1, adaptive streaming and hosted players are outside this version.

### Cookies

The HTTP section also has a cookie roundtrip: choose **Set and check** to follow a redirect that sets an HttpOnly cookie, then reload with **r** or choose **Check again** to confirm it remains present. Choose **Clear and check** to expire it and follow the redirect to the absent status. The server reports only whether the cookie is present.

### Browser-shell walkthrough

Some features act on the browser shell rather than the page. With the showcase open:

- Click a section link, the linked page, or a fragment link; then use **b** / **f** (or the top-row Back / Forward buttons) and **r** to inspect navigation and history.
- Press **Ctrl-L**, enter a local path or URL, and press **Enter**. Press **Esc** while editing to cancel. The top-row reload button stops a pending load.
- Scroll with the wheel, arrow keys, or Page Up / Page Down. Resize across the showcase breakpoint to check reflow.
- Drag over text and press **Ctrl-C** to copy. Press **q** or **Esc** to quit and restore the terminal.

The showcase covers implemented page and shell behavior, not full Web-platform compatibility. Tabs and split views, MHTML, alternate image modes, canvas/frames/WebAssembly, Fetch/XHR, local storage, `matchMedia`, dynamic script/style injection, and JavaScript-driven navigation remain outside the current supported set.

## How it works

The [demo page](src/page.html) contains the HTML, CSS media query, and JavaScript. Blitz parses the HTML and uses Stylo and Taffy for styling and box layout. Our renderer maps boxes and text to terminal cells and draws them with Crossterm. The CSS viewport assigns eight pixels per column. The prototype uses Blitz and Stylo without embedding the Servo browser engine.

The reader samples four quadrants of each image cell and chooses a block character and two colors to represent them. Transparent pixels blend into the page background. The bundled demo runs its own script in V8 through `deno_core`. Its Rust binding exposes `document.querySelector()` and `textContent` on the same document Blitz lays out.

Run the checks with `cargo test --locked`. The first build needs access to Cargo dependencies and the prebuilt V8 library for a supported target.
