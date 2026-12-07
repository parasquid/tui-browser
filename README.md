# Rust terminal browser

Open a live article or a saved HTML page in an interactive terminal:

```sh
cargo run --locked -- https://sphinx-rtd-theme.readthedocs.io/en/stable/index.html
cargo run --locked -- https://en.wikipedia.org/wiki/Philippines
cargo run --locked -- /path/to/saved/index.html
```

Live URLs use the system `curl`. For offline reading, keep the saved page's stylesheets, images, and linked pages in their original relative locations. Use the wheel, arrows, or Page Up/Page Down to scroll. Click a link or use Tab and Enter. Press **b** for back, **f** for forward, **r** to reload, and **q** to quit. Page scripts stay inactive on live and saved articles.

Run the bundled interactive demo with no arguments:

```sh
cargo run --locked
```

Start at about 147 columns by 33 rows. Click the button in the article, or press Tab and Enter. The page's handler replaces a paragraph in the live document. Narrow the terminal to 95 columns or fewer to stack the sidebar below the article. Scroll with the wheel or arrow keys. Press **q** or **Esc** to quit.

## How it works

The [demo page](src/page.html) contains the HTML, CSS media query, and JavaScript. Blitz parses the HTML and uses Stylo and Taffy for styling and box layout. Our renderer maps boxes and text to terminal cells and draws them with Crossterm. The CSS viewport assigns eight pixels per column. The prototype uses Blitz and Stylo without embedding the Servo browser engine.

The reader samples four quadrants of each image cell and chooses a block character and two colors to represent them. Transparent pixels blend into the page background. The bundled demo runs its own script in V8 through `deno_core`. Its Rust binding exposes `document.querySelector()` and `textContent` on the same document Blitz lays out.

Run the checks with `cargo test --locked`. The first build needs access to Cargo dependencies and the prebuilt V8 library for a supported target.
