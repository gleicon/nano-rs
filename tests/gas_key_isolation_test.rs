//! The Google service-account key must never be readable by tenant JavaScript.
//!
//! `nano:gas` signs the OAuth assertion host-side, so the key is withheld from
//! `Nano.env` and only reachable through the `Nano.__gasSignJwt` host binding (whose
//! signing correctness is covered by the `gas_sign` unit tests).

use nano::runtime::apis::RuntimeAPIs;
use nano::runtime::vfs_bindings::set_current_env;
use nano::v8::initialize_platform;
use std::collections::HashMap;

fn run_js_with_env(env: HashMap<String, String>, code: &str) -> String {
    let _ = initialize_platform();
    set_current_env(env);
    let mut isolate = v8::Isolate::new(Default::default());
    let pinned = std::pin::pin!(v8::HandleScope::new(&mut isolate));
    let mut scope = pinned.init();
    let context = v8::Context::new(&scope, Default::default());
    RuntimeAPIs::bind_all(&mut scope, context);
    let mut cs = v8::ContextScope::new(&mut scope, context);
    let wrapped = format!("try {{ String((() => {{ {code} }})()) }} catch (e) {{ 'threw: ' + e }}");
    let src = v8::String::new(&cs, &wrapped).unwrap();
    let script = v8::Script::compile(&cs, src, None).expect("compile");
    let value = script.run(&cs).expect("run");
    value.to_string(&cs).unwrap().to_rust_string_lossy(&mut cs)
}

#[test]
fn the_service_account_key_is_withheld_from_nano_env() {
    let mut env = HashMap::new();
    env.insert(
        "GOOGLE_SERVICE_ACCOUNT_KEY".to_string(),
        r#"{"client_email":"svc@x.iam","private_key":"SECRET-DO-NOT-LEAK"}"#.to_string(),
    );
    env.insert("PUBLIC_FLAG".to_string(), "ok".to_string());

    // The key is absent from Nano.env; a normal var is still present.
    let out = run_js_with_env(
        env,
        "return [typeof Nano.env.GOOGLE_SERVICE_ACCOUNT_KEY, Nano.env.PUBLIC_FLAG].join(',');",
    );
    assert_eq!(out, "undefined,ok", "the key must not appear in Nano.env");
}

#[test]
fn the_key_bytes_are_not_reachable_through_any_env_property() {
    let mut env = HashMap::new();
    env.insert(
        "GOOGLE_SERVICE_ACCOUNT_KEY".to_string(),
        "SECRET-DO-NOT-LEAK".to_string(),
    );
    let out = run_js_with_env(
        env,
        "return Object.values(Nano.env).join('|') + '::' + Object.keys(Nano.env).join('|');",
    );
    assert!(!out.contains("SECRET-DO-NOT-LEAK"), "key value leaked: {out}");
    assert!(
        !out.contains("GOOGLE_SERVICE_ACCOUNT_KEY"),
        "key name leaked: {out}"
    );
}

#[test]
fn the_sign_binding_exists_and_refuses_when_no_key_is_set() {
    // No GOOGLE_SERVICE_ACCOUNT_KEY in env -> binding present, returns null.
    let out = run_js_with_env(
        HashMap::new(),
        "return typeof Nano.__gasSignJwt + ',' + String(Nano.__gasSignJwt());",
    );
    assert_eq!(out, "function,null");
}
