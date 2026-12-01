use super::config::{is_secret_path, js_number, js_to_number, reconcile};
use gjc_session::settings_migrate::migrate_raw;
use super::quick_lane::classify;
use super::session;
use super::{dispatch, parse, route_models, CliParseError};
use serde_json::json;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn dispatch_는_명령_이름만_서브커맨드로_본다() {
    // 원본 isSubcommand: 대시·@로 시작하거나 명령 이름이 아니면 프롬프트다.
    assert_eq!(dispatch(&argv(&["config를 고쳐"]), "gjc"), None);
    assert_eq!(dispatch(&argv(&["--config"]), "gjc"), None);
    assert_eq!(dispatch(&argv(&["@config"]), "gjc"), None);
    assert_eq!(dispatch(&argv(&[]), "gjc"), None);
}

#[test]
fn route_models_는_목록_플래그로_바꾼다() {
    assert_eq!(route_models(&argv(&["models"])), argv(&["--list-models"]));
    assert_eq!(route_models(&argv(&["models", "opus", "4"])), argv(&["--list-models", "opus 4"]));
    assert_eq!(route_models(&argv(&["models", "presets"])), argv(&["models", "presets"]));
    assert_eq!(route_models(&argv(&["config", "list"])), argv(&["config", "list"]));
}

#[test]
fn 구문_오류_문구는_node_parseargs와_같다() {
    let def = super::skills::def();
    let err = |args: &[&str]| match parse(&def, &argv(args)) {
        Err(CliParseError(m)) => m,
        Ok(_) => panic!("오류여야 한다"),
    };
    assert_eq!(err(&["discover", "--source", "bad"]), "Expected --source to be one of: all, project, user; got \"bad\"");
    assert_eq!(err(&["discover", "--limit", "abc"]), "Expected integer for --limit, got \"abc\"");
    assert_eq!(err(&["list", "--json=1"]), "Option '--json' does not take an argument");
    assert_eq!(err(&["list", "-jx"]), "Unknown option 'j'. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- \"j\"");
}

#[test]
fn js_숫자_표기() {
    assert_eq!(js_number(1e21), "1e+21");
    assert_eq!(js_number(0.000001), "0.000001");
    assert_eq!(js_number(1e-7), "1e-7");
    assert_eq!(js_number(123.5), "123.5");
    assert_eq!(js_to_number(" 0x10 "), Some(16.0));
    assert_eq!(js_to_number(""), Some(0.0));
    assert_eq!(js_to_number("inf"), None);
    assert_eq!(js_to_number("1_0"), None);
}

#[test]
fn 설정_마이그레이션과_스키마_맞춤() {
    let dir = std::env::temp_dir().join("gjcn-subcmd-test-no-themes");
    let mut raw = json!({"theme": "dark", "ask": {"timeout": 30000}, "queueMode": "all", "interruptMode": "wait"});
    migrate_raw(&mut raw, &dir);
    assert_eq!(raw["theme"], json!({"dark": "red-claw"}));
    assert_eq!(raw["ask"]["timeout"], 30);
    assert_eq!(raw["steeringMode"], "all");
    assert_eq!(raw["toolInterruptPolicy"], "finish_tools");
    assert_eq!(raw["configSchemaVersion"], 2);
    // 미래 버전은 건드리지 않는다.
    let mut future = json!({"configSchemaVersion": 9, "queueMode": "all"});
    migrate_raw(&mut future, &dir);
    assert_eq!(future["queueMode"], "all");
    let (settings, issues) = reconcile(&json!({"bogus": 1, "hideThinkingBlock": "maybe", "retry": {"maxRetries": "12"}}));
    let kinds: Vec<(&str, &str)> = issues.iter().map(|i| (i.kind, i.path.as_str())).collect();
    assert_eq!(kinds, [("unknown", "bogus"), ("invalid", "hideThinkingBlock"), ("coerced", "retry.maxRetries")]);
    assert_eq!(settings["retry"]["maxRetries"], 12);
}

#[test]
fn 비밀_경로_판정() {
    assert!(is_secret_path("providers.exaApiKey"));
    assert!(is_secret_path("x.authToken"));
    assert!(!is_secret_path("retry.maxRetries"));
}

#[test]
fn quick_lane_분류() {
    assert_eq!(classify("fix src/hooks/bridge.ts").lane, "quick");
    assert_eq!(classify("   ").exclusions, ["empty request"]);
    assert_eq!(classify("make it better").lane, "deep");
}

#[test]
fn session_생성시각_정규화() {
    assert_eq!(session::normalize_created_at("1700000000"), "2023-11-14T22:13:20.000Z");
    assert_eq!(session::normalize_created_at("abc"), "abc");
    assert_eq!(session::normalize_created_at("0"), "0");
}
