use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_tui_browser::{element_rect, viewport_for_terminal};

fn html_document(html: &str, cols: u16) -> HtmlDocument {
    let mut document = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(viewport_for_terminal(cols, 39)),
            ..DocumentConfig::default()
        },
    );
    document.resolve(0.0);
    document
}

fn rect(document: &HtmlDocument, selector: &str) -> blitz_tui_browser::BoxRect {
    element_rect(document, selector).unwrap_or_else(|| panic!("missing layout box: {selector}"))
}

fn inline_line_count(document: &HtmlDocument, selector: &str) -> usize {
    let id = document
        .query_selector(selector)
        .unwrap()
        .unwrap_or_else(|| panic!("missing selector: {selector}"));
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .and_then(|element| element.inline_layout_data.as_ref())
        .map(|layout| layout.layout.lines().count())
        .unwrap_or_else(|| panic!("missing inline layout: {selector}"))
}

#[test]
fn table_row_groups_contiguous_non_cells_and_keeps_next_cell_separate() {
    let html = include_str!("fixtures/table-row-anonymous.html");
    let document = html_document(html, 126);
    let block = rect(&document, "#block");
    let inline = rect(&document, "#inline");
    let real_cell = rect(&document, "#real-cell");
    let table = rect(&document, "#grid");

    // Chrome 159 at a 1008x760 CSS viewport measures this 480px fixed table
    // as a 400px anonymous cell followed by the explicit 80px table-cell.
    assert!((table.width - 480.0).abs() <= 1.0, "{table:?}");
    assert!((table.height - 44.0).abs() <= 1.0, "{table:?}");
    assert!(block.x.abs() <= 1.0 && block.y.abs() <= 1.0, "{block:?}");
    assert!((block.width - 400.0).abs() <= 1.0, "{block:?}");
    assert!((block.height - 24.0).abs() <= 1.0, "{block:?}");
    assert!(inline.x.abs() <= 1.0, "{inline:?}");
    assert!((inline.y - 24.0).abs() <= 1.0, "{inline:?}");
    assert!((inline.width - 40.0).abs() <= 1.0, "{inline:?}");
    assert!((inline.height - 20.0).abs() <= 1.0, "{inline:?}");
    assert!((real_cell.x - 400.0).abs() <= 1.0, "{real_cell:?}");
    assert!(real_cell.y.abs() <= 1.0, "{real_cell:?}");
    assert!((real_cell.width - 80.0).abs() <= 1.0, "{real_cell:?}");
    assert!(real_cell.height > 0.0, "{real_cell:?}");

    assert!(
        block.width > 0.0 && block.height > 0.0,
        "block child has no layout: {block:?}"
    );
    assert!(
        inline.width > 0.0 && inline.height > 0.0,
        "inline child has no layout: {inline:?}"
    );
    assert!(
        inline.y + 0.5 >= block.y + block.height,
        "contiguous block and inline children were not laid out together in source flow: {block:?} / {inline:?}"
    );
    assert!(
        real_cell.x >= block.x + block.width - 1.0,
        "the following real table-cell did not occupy the next column: {block:?} / {real_cell:?}"
    );
}

#[test]
fn wrappable_caption_does_not_expand_inline_table_to_max_content_width() {
    let html = include_str!("fixtures/caption-intrinsic.html");
    let document = html_document(html, 126);
    let table = rect(&document, "#wrappable-table");
    let caption = rect(&document, "#wrappable-caption");

    assert!(
        (table.width - 100.0).abs() <= 1.0,
        "wrappable caption's max-content width expanded a 200px inline-table to {}px",
        table.width
    );
    assert!(
        (caption.width - table.width).abs() <= 1.0,
        "caption did not resolve against the used table width: {caption:?} / {table:?}"
    );
    assert!(
        inline_line_count(&document, "#wrappable-caption") >= 2,
        "wrappable caption was not laid out across multiple lines"
    );
}

#[test]
fn unbreakable_caption_contributes_its_min_content_width() {
    let html = include_str!("fixtures/caption-intrinsic.html");
    let document = html_document(html, 126);
    let table = rect(&document, "#unbreakable-table");
    let caption = rect(&document, "#unbreakable-caption");

    assert!(
        table.width > 200.0,
        "a caption with a 100-character unbreakable word did not raise the table min-content width: {table:?}"
    );
    assert!(
        (caption.width - table.width).abs() <= 1.0,
        "unbreakable caption did not resolve against the used table width: {caption:?} / {table:?}"
    );
    assert_eq!(inline_line_count(&document, "#unbreakable-caption"), 1);
}

#[test]
fn existing_caption_shapes_and_float_clearance_keep_their_geometry() {
    let html = include_str!("fixtures/long-caption.html");
    let document = html_document(html, 126);

    for (figure_selector, caption_selector, content_selector, top) in [
        (
            "#figure-implicit-bottom",
            "#figure-implicit-bottom figcaption",
            "#figure-implicit-bottom .cell",
            false,
        ),
        (
            "#figure-implicit-top",
            "#figure-implicit-top figcaption",
            "#figure-implicit-top .cell",
            true,
        ),
        (
            "#figure-explicit-bottom",
            "#figure-explicit-bottom figcaption",
            "#figure-explicit-bottom .cell",
            false,
        ),
    ] {
        let figure = rect(&document, figure_selector);
        let caption = rect(&document, caption_selector);
        let content = rect(&document, content_selector);
        assert!(figure.width <= 240.0, "{figure_selector}: {figure:?}");
        assert!(
            (caption.width - figure.width).abs() <= 1.0,
            "{caption_selector}: caption and table widths differ: {caption:?} / {figure:?}"
        );
        assert!(caption.height >= 36.0, "{caption_selector}: {caption:?}");
        assert_eq!(
            caption.y < content.y,
            top,
            "caption order: {caption:?} / {content:?}"
        );
    }

    let fixed = rect(&document, "#figure-direct-fixed");
    let direct = rect(&document, "#figure-direct-fixed .direct-content");
    assert!((fixed.width - 200.0).abs() <= 1.0, "{fixed:?}");
    assert!(
        (direct.width - fixed.width).abs() <= 1.0,
        "{direct:?} / {fixed:?}"
    );

    let text_figure = rect(&document, "#figure-direct-text");
    let text_caption = rect(&document, "#figure-direct-text figcaption");
    assert!(
        text_figure.height >= text_caption.height + 18.0,
        "{text_figure:?} / {text_caption:?}"
    );

    let short_figure = rect(&document, "#figure-short-bottom");
    let short_caption = rect(&document, "#figure-short-bottom figcaption");
    assert!(
        (short_caption.width - short_figure.width).abs() <= 1.0,
        "{short_figure:?} / {short_caption:?}"
    );

    let float = rect(&document, "#figure-float-bottom");
    let after = rect(&document, "#after-float");
    assert!(
        after.y + 0.5 >= float.y + float.height,
        "float={float:?}, after={after:?}"
    );
}

#[test]
fn repeated_relayout_after_text_mutation_and_resize_does_not_duplicate_anonymous_content() {
    let html = include_str!("fixtures/table-row-anonymous.html");
    let mut document = html_document(html, 126);
    let table_id = document.query_selector("#grid").unwrap().unwrap();
    let row_id = document.query_selector("#row").unwrap().unwrap();
    let block_id = document.query_selector("#block").unwrap().unwrap();
    let text_id = *document.mutate().child_ids(block_id).first().unwrap();
    let original_children = document.mutate().child_ids(row_id).to_vec();
    let first_anon_count = document.get_node(table_id).unwrap().anonymous_blocks.len();
    assert_eq!(
        first_anon_count, 1,
        "expected one anonymous wrapper for the contiguous non-cell run"
    );

    for (cols, text) in [
        (126, "first block"),
        (60, "a longer mutated first block"),
        (126, "first block"),
        (60, "a longer mutated first block"),
    ] {
        document.set_viewport(viewport_for_terminal(cols, 39));
        document.mutate().set_node_text(text_id, text);
        document.resolve(0.0);
        document.resolve(0.0);

        let row = document.get_node(row_id).unwrap();
        let table = document.get_node(table_id).unwrap();
        let row_text = row.text_content();
        assert_eq!(row.children.as_slice(), original_children.as_slice());
        assert_eq!(
            table.anonymous_blocks.len(),
            first_anon_count,
            "anonymous boxes accumulated after resize/mutation"
        );
        assert_eq!(
            row_text.matches(text).count(),
            1,
            "mutated text was duplicated: {row_text:?}"
        );
        assert_eq!(
            row_text.matches("following inline").count(),
            1,
            "inline sibling was duplicated: {row_text:?}"
        );
        assert_eq!(
            row_text.matches("real cell").count(),
            1,
            "next table-cell was duplicated: {row_text:?}"
        );

        let block = rect(&document, "#block");
        let inline = rect(&document, "#inline");
        let real_cell = rect(&document, "#real-cell");
        assert!(block.width > 0.0 && inline.width > 0.0 && real_cell.width > 0.0);
        assert!(
            inline.y + 0.5 >= block.y + block.height,
            "block/inline flow changed after relayout: {block:?} / {inline:?}"
        );
        assert!(
            real_cell.x >= block.x + block.width - 1.0,
            "real cell merged with anonymous run: {block:?} / {real_cell:?}"
        );
    }
}

#[test]
fn wide_auto_table_clears_below_right_float_in_preceding_sibling_and_section() {
    let wide_table_cols = r#"
        <table>
            <thead><tr>
                <th>Country</th><th>Capital</th><th>Area_km2</th><th>Population</th><th>Density_per_km2</th><th>Notes_long_unwrapped_column_header</th>
            </tr></thead>
            <tbody><tr>
                <td>Brunei</td><td>Bandar_Seri_Begawan</td><td>5,765</td><td>460,345</td><td>80</td><td>Sultanate_on_Borneo</td>
            </tr></tbody>
        </table>
    "#;

    // Case 1: Floating figure in outer block followed by <section> containing wide table
    // (mirrors Wikipedia's Southeast Asia Sovereign states layout).
    let html_section = format!(
        r#"<!doctype html><html><head><style>
            body {{ margin: 0; font: 16px/20px monospace; width: 768px; }}
            #fig {{ float: right; width: 260px; height: 240px; margin: 0 0 8px 16px; }}
            table {{ width: auto; border-collapse: collapse; }}
            th, td {{ border: 1px solid #888; padding: 4px; }}
        </style></head><body>
            <figure id="fig">Map of region</figure>
            <section id="sec">{wide_table_cols}</section>
        </body></html>"#
    );
    let doc_section = html_document(&html_section, 100);
    let fig = rect(&doc_section, "#fig");
    let tbl = rect(&doc_section, "#sec table");
    assert!(
        tbl.y + 1.0 >= fig.y + fig.height,
        "wide table inside child <section> overlapped right-floated figure: fig={fig:?}, tbl={tbl:?}"
    );

    // Case 2: Direct sibling wide table after right-floated figure.
    let html_direct = format!(
        r#"<!doctype html><html><head><style>
            body {{ margin: 0; font: 16px/20px monospace; width: 768px; }}
            #fig {{ float: right; width: 260px; height: 240px; margin: 0 0 8px 16px; }}
            table {{ width: auto; }}
        </style></head><body>
            <figure id="fig">Map</figure>
            {wide_table_cols}
        </body></html>"#
    );
    let doc_direct = html_document(&html_direct, 100);
    let fig_direct = rect(&doc_direct, "#fig");
    let tbl_direct = rect(&doc_direct, "table");
    assert!(
        tbl_direct.y + 1.0 >= fig_direct.y + fig_direct.height,
        "direct sibling wide table overlapped right float: fig={fig_direct:?}, tbl={tbl_direct:?}"
    );

    // Case 3: Table following a wrapper div containing a same-BFC right-floated figure.
    let html_wrapped_float = format!(
        r#"<!doctype html><html><head><style>
            body {{ margin: 0; font: 16px/20px monospace; width: 768px; }}
            #fig {{ float: right; width: 260px; height: 240px; margin: 0 0 8px 16px; }}
            table {{ width: auto; }}
        </style></head><body>
            <div id="wrap"><figure id="fig">Map</figure></div>
            {wide_table_cols}
        </body></html>"#
    );
    let doc_wrapped = html_document(&html_wrapped_float, 100);
    let fig_wrapped = rect(&doc_wrapped, "#fig");
    let tbl_wrapped = rect(&doc_wrapped, "table");
    assert!(
        tbl_wrapped.y + 1.0 >= fig_wrapped.y + fig_wrapped.height,
        "wide table after same-BFC wrapped float overlapped float: fig={fig_wrapped:?}, tbl={tbl_wrapped:?}"
    );

    // Case 4: Table wider than full container still clears below the float without infinite loop/overlap.
    let html_overflow = r#"<!doctype html><html><head><style>
        body { margin: 0; font: 16px/20px monospace; width: 400px; }
        #fig { float: right; width: 160px; height: 180px; }
        td { white-space: nowrap; }
    </style></head><body>
        <figure id="fig">Map</figure>
        <section>
            <table id="wide"><tr><td>AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</td></tr></table>
        </section>
    </body></html>"#;
    let doc_overflow = html_document(html_overflow, 60);
    let fig_ov = rect(&doc_overflow, "#fig");
    let tbl_ov = rect(&doc_overflow, "#wide");
    assert!(
        tbl_ov.y + 1.0 >= fig_ov.y + fig_ov.height,
        "container-overflowing table must still clear below float: fig={fig_ov:?}, tbl={tbl_ov:?}"
    );
}

#[test]
fn narrow_auto_table_stays_beside_right_float_and_respects_content_box_borders() {
    let html = r#"<!doctype html><html><head><style>
        body { margin: 0; font: 16px/20px monospace; width: 768px; }
        #fig { float: right; width: 200px; height: 240px; margin: 0 0 8px 16px; }
        #narrow { width: auto; box-sizing: content-box; border: 8px solid #888; padding: 8px; }
        #narrow td { padding: 0; }
    </style></head><body>
        <figure id="fig">Right float</figure>
        <section>
            <table id="narrow"><tr><td>A</td><td>B</td></tr></table>
        </section>
    </body></html>"#;
    let doc = html_document(html, 100);
    let fig = rect(&doc, "#fig");
    let tbl = rect(&doc, "#narrow");
    assert!(
        tbl.y < fig.y + fig.height,
        "contrasting case: narrow table that fits beside right float should remain beside it: fig={fig:?}, tbl={tbl:?}"
    );
    assert!(
        tbl.x + tbl.width <= fig.x + 1.0,
        "narrow table beside float must not extend into float box: fig={fig:?}, tbl={tbl:?}"
    );
}
