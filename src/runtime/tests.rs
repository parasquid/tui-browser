use super::*;
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::rc::Rc;
use std::thread;
use std::time::Duration;

fn page(html: &str) -> SharedDocument {
    let mut document = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(crate::viewport_for_reader_terminal(80, 24)),
            ..DocumentConfig::default()
        },
    );
    crate::configure_terminal_text_layout(&mut document);
    document.resolve(0.0);
    Rc::new(RefCell::new(document))
}

#[test]
fn page_script_creates_appends_moves_and_mutates_live_blitz_nodes() {
    let document = page(
        r#"<!doctype html><html><body>
            <div id="list"><p id="first">Alpha</p></div>
            <div id="other"></div>
        </body></html>"#,
    );
    let mut runtime = PageRuntime::new(
        document.clone(),
        r##"
        const list = document.getElementById("list");
        const first = document.querySelector("#first");
        const second = document.createElement("p");
        second.id = "second";
        second.textContent = "Beta";
        list.append(second, " Gamma");
        document.getElementById("other").append(first);
        if (document.getElementById("second") !== second) {
            throw new Error("wrapper identity mismatch");
        }
        "##
        .to_owned(),
    )
    .unwrap();
    assert!(runtime.take_dom_dirty());
    let doc = document.borrow();
    let list_id = doc.get_element_by_id("list").unwrap();
    let other_id = doc.get_element_by_id("other").unwrap();
    assert!(doc.get_node(list_id).unwrap().text_content().contains("Beta"));
    assert!(doc.get_node(list_id).unwrap().text_content().contains("Gamma"));
    assert_eq!(doc.get_node(other_id).unwrap().text_content().trim(), "Alpha");
}

#[test]
fn page_runtime_dispatches_cancelable_bubbling_submit_and_click() {
    let document = page(
        r#"<!doctype html><html><body>
            <form id="f"><button id="btn" type="submit">Send</button></form>
            <div id="log"></div>
        </body></html>"#,
    );
    let mut runtime = PageRuntime::new(
        document.clone(),
        r#"
        const log = document.getElementById("log");
        document.getElementById("f").addEventListener("submit", (e) => {
            e.preventDefault();
            log.textContent = "submitted:" + (e.submitter ? e.submitter.id : "none");
        });
        document.getElementById("btn").addEventListener("click", (e) => {
            log.textContent = "clicked:" + e.target.id;
        });
        "#
        .to_owned(),
    )
    .unwrap();

    let btn_id = document.borrow().get_element_by_id("btn").unwrap();
    let canceled_click = runtime.dispatch_event(btn_id, "click", true, true).unwrap();
    assert!(!canceled_click);
    assert_eq!(
        document
            .borrow()
            .get_node(document.borrow().get_element_by_id("log").unwrap())
            .unwrap()
            .text_content(),
        "clicked:btn"
    );

    let canceled_submit = runtime.dispatch_submit(btn_id).unwrap();
    assert!(canceled_submit);
    assert_eq!(
        document
            .borrow()
            .get_node(document.borrow().get_element_by_id("log").unwrap())
            .unwrap()
            .text_content(),
        "submitted:btn"
    );
}

#[test]
fn page_script_uses_live_blitz_form_values_focus_and_disabled_state() {
    let document = page(
        r#"<!doctype html><html><body>
            <input id="name" type="text" value="init">
            <button id="go">Go</button>
        </body></html>"#,
    );
    let _runtime = PageRuntime::new(
        document.clone(),
        r#"
        const input = document.getElementById("name");
        const go = document.getElementById("go");
        input.value = "updated";
        input.focus();
        go.disabled = true;
        if (input.value !== "updated") throw new Error("value mismatch");
        if (!go.disabled) throw new Error("disabled mismatch");
        if (document.activeElement !== input) throw new Error("activeElement mismatch");
        "#
        .to_owned(),
    )
    .unwrap();
    let doc = document.borrow();
    let go_id = doc.get_element_by_id("go").unwrap();
    assert!(
        doc.get_node(go_id)
            .unwrap()
            .element_data()
            .unwrap()
            .has_attr(blitz_dom::local_name!("disabled"))
    );
}

#[test]
fn inline_script_flips_document_element_classname_and_reveals_css_controlled_panel() {
    let html = r#"<!doctype html><html class="client-nojs"><head><style>
        .client-nojs #appearance { display: none; }
        .client-js #appearance { display: block; }
    </style><script>
        document.cookie = "prefs=wide";
        document.documentElement.className = document.documentElement.className.replace("client-nojs", "client-js");
        document.getElementById("appearance").setAttribute("data-ready", "yes");
        document.getElementById("appearance").classList.add("active");
    </script></head><body>
        <div id="appearance">Appearance Panel</div>
    </body></html>"#;
    let document = page(html);
    let url = Url::parse("https://en.wikipedia.org/wiki/Test").unwrap();
    let mut runtime = PageRuntime::new_for_page(document.clone(), &url, None).unwrap();
    assert!(runtime.take_dom_dirty());
    assert!(
        runtime.recorded_errors().is_empty(),
        "unexpected script errors: {:?}",
        runtime.recorded_errors()
    );

    document.borrow_mut().resolve(0.0);
    let doc = document.borrow();
    let panel_id = doc.get_element_by_id("appearance").unwrap();
    assert_eq!(doc.resolved_style_value(panel_id, "display"), "block");
    let panel_el = doc.get_node(panel_id).unwrap().element_data().unwrap();
    assert_eq!(panel_el.attr(blitz_dom::LocalName::from("data-ready")), Some("yes"));
    assert_eq!(panel_el.attr(blitz_dom::local_name!("class")), Some("active"));
    let html_el = doc.root_element().element_data().unwrap();
    assert_eq!(html_el.attr(blitz_dom::local_name!("class")), Some("client-js"));
}

#[test]
fn local_scripts_execute_in_document_order_with_defer_dcl_and_error_isolation() {
    let dir = std::env::temp_dir().join(format!(
        "blitz-js-order-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("ext.js"),
        r#"window.order.push("ext"); console.log("ran ext");"#,
    )
    .unwrap();
    fs::write(
        dir.join("deferred.js"),
        r#"window.order.push("defer");"#,
    )
    .unwrap();
    let html_path = dir.join("index.html");
    let html = r#"<!doctype html><html><head>
        <script type="application/json">{"ignored": true}</script>
        <script>window.order = ["inline1"];</script>
        <script defer src="deferred.js"></script>
        <script>throw new Error("boom in middle");</script>
        <script src="ext.js"></script>
        <script>
            document.addEventListener("DOMContentLoaded", () => {
                window.order.push("dcl:" + document.readyState);
                document.getElementById("out").textContent = window.order.join(",");
            });
            window.order.push("inline2");
        </script>
    </head><body><p id="out">pending</p></body></html>"#;
    fs::write(&html_path, html).unwrap();

    let document = page(html);
    let url = Url::from_file_path(&html_path).unwrap();
    let runtime = PageRuntime::new_for_page(document.clone(), &url, Some(&dir)).unwrap();
    assert_eq!(runtime.recorded_errors().len(), 1);
    assert!(runtime.recorded_errors()[0].contains("boom in middle"));

    let out_text = {
        let doc = document.borrow();
        doc.get_node(doc.get_element_by_id("out").unwrap())
            .unwrap()
            .text_content()
    };
    assert_eq!(out_text, "inline1,ext,inline2,defer,dcl:interactive");
    let logs = {
        let state = runtime.runtime.op_state();
        let state = state.borrow();
        state.borrow::<ConsoleBuffer>().entries()
    };
    assert!(logs.iter().any(|entry| entry == "[log] ran ext"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn timers_schedule_fire_and_clear_cleanly() {
    let document = page(r#"<!doctype html><html><body><p id="status">0</p></body></html>"#);
    let url = Url::parse("https://example.test/").unwrap();
    let mut runtime = PageRuntime::new_for_page(document.clone(), &url, None).unwrap();
    runtime
        .execute_script_isolated(
            "timers.js",
            r#"
            const el = document.getElementById("status");
            const canceled = setTimeout(() => { el.textContent = "BAD"; }, 0);
            clearTimeout(canceled);
            setTimeout(() => { el.textContent = "FIRED"; }, 1);
            "#
            .to_owned(),
        )
        .unwrap();
    assert!(runtime.next_timer_deadline().is_some());
    thread::sleep(Duration::from_millis(10));
    assert!(runtime.poll());
    let text = {
        let doc = document.borrow();
        doc.get_node(doc.get_element_by_id("status").unwrap())
            .unwrap()
            .text_content()
    };
    assert_eq!(text, "FIRED");
    assert!(runtime.next_timer_deadline().is_none());
}

#[test]
fn http_external_script_fetches_asynchronously_and_mutates_dom() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            let body = r#"document.getElementById("target").textContent = "from-http-script";"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let html = format!(
        r#"<!doctype html><html><head><script src="http://{addr}/app.js"></script></head><body><div id="target">initial</div></body></html>"#
    );
    let document = page(&html);
    let url = Url::parse(&format!("http://{addr}/index.html")).unwrap();
    let mut runtime = PageRuntime::new_for_page(document.clone(), &url, None).unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    while runtime.has_pending_scripts() && Instant::now() < deadline {
        runtime.poll();
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!runtime.has_pending_scripts());
    let text = {
        let doc = document.borrow();
        doc.get_node(doc.get_element_by_id("target").unwrap())
            .unwrap()
            .text_content()
    };
    assert_eq!(text, "from-http-script");
    let _ = server.join();
}

#[test]
fn page_runtime_enters_tokio_context_for_v8_delayed_tasks() {
    let passed = thread::spawn(|| {
        let document = page("<!doctype html><html><body><div id='x'>hi</div></body></html>");
        let mut runtime = PageRuntime::new(
            document,
            "let arr = []; for (let i = 0; i < 2000; i++) arr.push('item-' + i);".into(),
        )
        .unwrap();
        let has_ctx = runtime.has_tokio_runtime_context();
        runtime.poll();
        has_ctx
    })
    .join()
    .expect("worker thread should not panic");
    assert!(
        passed,
        "PageRuntime must enter a live Tokio runtime context before creating JsRuntime"
    );
}

#[test]
fn form_controls_properties_dialog_popover_and_reset_work_via_js() {
    let document = page(
        r#"<!doctype html><html><body>
            <form id="f">
              <input id="txt" type="text" value="init">
              <input id="cb" type="checkbox">
              <input id="ra" type="radio" name="g" checked>
              <input id="rb" type="radio" name="g">
              <select id="sel">
                <option value="one">One</option>
                <option value="two">Two</option>
              </select>
            </form>
            <dialog id="dlg">Hi</dialog>
            <div id="pop" popover>Menu</div>
        </body></html>"#,
    );
    let _runtime = PageRuntime::new(
        document.clone(),
        r#"
        const f = document.getElementById("f");
        const txt = document.getElementById("txt");
        const cb = document.getElementById("cb");
        const ra = document.getElementById("ra");
        const rb = document.getElementById("rb");
        const sel = document.getElementById("sel");
        const dlg = document.getElementById("dlg");
        const pop = document.getElementById("pop");

        txt.focus();
        if (document.activeElement !== txt) throw new Error("focus failed");
        txt.blur();
        if (document.activeElement === txt) throw new Error("blur failed");

        txt.readOnly = true;
        if (!txt.readOnly) throw new Error("readOnly getter failed");

        cb.checked = true;
        if (!cb.checked) throw new Error("checkbox checked failed");

        rb.checked = true;
        if (!rb.checked || ra.checked) throw new Error("radio exclusivity failed");

        sel.selectedIndex = 1;
        if (sel.selectedIndex !== 1 || sel.value !== "two") throw new Error("select selectedIndex failed");
        sel.value = "one";
        if (sel.selectedIndex !== 0 || sel.value !== "one") throw new Error("select value setter failed");

        txt.value = "changed";
        sel.selectedIndex = 1;
        f.reset();
        if (txt.value !== "init" || cb.checked || sel.value !== "one") throw new Error("form reset failed");

        dlg.showModal();
        if (!dlg.open) throw new Error("dialog showModal failed");
        dlg.close();
        if (dlg.open) throw new Error("dialog close failed");

        pop.showPopover();
        if (!pop.hasAttribute("data-blitz-popover-open")) throw new Error("showPopover failed");
        pop.togglePopover();
        if (pop.hasAttribute("data-blitz-popover-open")) throw new Error("togglePopover failed");
        "#
        .to_owned(),
    )
    .unwrap();
    assert!(_runtime.recorded_errors().is_empty(), "errors: {:?}", _runtime.recorded_errors());
}

#[test]
fn dispatch_input_change_and_cancelable_reset_events() {
    let document = page(
        r#"<!doctype html><html><body>
            <form id="f"><input id="q" type="text" value="a"></form>
            <div id="log"></div>
        </body></html>"#,
    );
    let (form_id, q_id, log_id) = {
        let doc = document.borrow();
        (
            doc.get_element_by_id("f").unwrap(),
            doc.get_element_by_id("q").unwrap(),
            doc.get_element_by_id("log").unwrap(),
        )
    };
    let mut runtime = PageRuntime::new(
        document.clone(),
        r#"
        const log = document.getElementById("log");
        document.body.addEventListener("input", (e) => { log.textContent += "I:" + e.target.id + ";"; });
        document.body.addEventListener("change", (e) => { log.textContent += "C:" + e.target.id + ";"; });
        document.getElementById("f").addEventListener("reset", (e) => {
          log.textContent += "R;";
          if (document.getElementById("q").value === "lock") e.preventDefault();
        });
        "#
        .to_owned(),
    )
    .unwrap();
    runtime.dispatch_input_and_change_isolated(q_id, true, true);
    assert!(!runtime.dispatch_reset_isolated(form_id));
    crate::forms::set_text_control_value(&mut document.borrow_mut(), q_id, "lock");
    assert!(runtime.dispatch_reset_isolated(form_id));
    let logged = document.borrow().get_node(log_id).unwrap().text_content();
    assert_eq!(logged, "I:q;C:q;R;R;");
}
