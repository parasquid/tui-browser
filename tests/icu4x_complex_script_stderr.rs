use blitz_tui_browser::reader::load_page;
use std::{
    env, fs,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const CHILD_TEST: &str = "load_complex_script_fixture_child";
const CHILD_ENV: &str = "BLITZ_TUI_COMPLEX_SCRIPT_CHILD";
const MISSING_MODEL: &str = "icu4x data error: no segmentation model for complex script:";
const HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Complex script fixture</title></head>
<body><main>
<h1>Complex script line breaking</h1>
<p lang="zh">中文資料を読みます。日本語の文章を折り返します。</p>
<p lang="km">ភាសាខ្មែរគឺជាភាសាដែលប្រើក្នុងការសាកល្បងបំបែកបន្ទាត់។</p>
<p lang="lo">ພາສາລາວໃຊ້ສຳລັບການທົດສອງການຕັດບັນທັດ</p>
<p lang="my">မြန်မာစာဖြင့် အရှည်တစ်ကြောင်း စမ်းသပ်ရန် စာသားကို ထည့်ပါ။</p>
<p lang="th">ภาษาไทยเป็นข้อความยาวสำหรับทดสอบการตัดคำและการขึ้นบรรทัดใหม่</p>
</main></body></html>"#;

#[test]
fn load_complex_script_fixture_child() {
    if env::var_os(CHILD_ENV).is_none() {
        return;
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after UNIX epoch")
        .as_nanos();
    let fixture_dir = env::temp_dir().join(format!(
        "blitz-tui-complex-script-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&fixture_dir).expect("create temporary fixture directory");
    let fixture_path = fixture_dir.join("complex-script.html");
    fs::write(&fixture_path, HTML).expect("write multilingual fixture");
    let result = load_page(&fixture_path, 100, 40);
    let _ = fs::remove_dir_all(&fixture_dir);
    let document = result.expect("load multilingual HTML fixture");
    assert!(document.query_selector("p").unwrap().is_some());
}

#[test]
fn complex_script_fixture_has_no_missing_model_stderr() {
    let output = Command::new(env::current_exe().expect("resolve integration test executable"))
        .arg("--exact")
        .arg(CHILD_TEST)
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .output()
        .expect("run isolated fixture loader child");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let missing_model_count = stderr
        .lines()
        .filter(|line| line.to_ascii_lowercase().contains(MISSING_MODEL))
        .count();

    assert!(
        output.status.success(),
        "fixture child failed with status {}:\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        stderr
    );
    assert_eq!(
        missing_model_count, 0,
        "expected no ICU4X missing-model stderr lines, found {missing_model_count}:\n{stderr}"
    );
}
