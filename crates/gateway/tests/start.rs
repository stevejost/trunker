//! How the `trunker-gateway` program starts, or refuses to. Every run
//! listens on `0.0.0.0`, which is refused last, so none stays running.

use std::process::Command;

/// What the program says when run with `options`, which must fail.
fn refusal(options: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_trunker-gateway"))
        .arg("--listen=0.0.0.0:0")
        .args(options)
        .env("TRUNKER_ENGINE_CREDENTIAL", "0".repeat(64))
        .env_remove("TRUNKER_DATABASE_URL")
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn without_sign_in_options_it_names_the_flag_and_exits() {
    let said = refusal(&[]);
    assert!(said.contains("--no-sign-in"), "{said}");
    assert!(said.contains("--oidc-issuer"), "{said}");
    assert!(!said.contains("listens on every interface"), "{said}");
}

#[test]
fn with_no_sign_in_it_gets_as_far_as_the_address() {
    let said = refusal(&["--no-sign-in"]);
    assert!(said.contains("listens on every interface"), "{said}");
}

#[test]
fn no_sign_in_and_a_provider_contradict_each_other() {
    let said = refusal(&[
        "--no-sign-in",
        "--oidc-issuer=https://id.example",
        "--oidc-client-id=app",
        "--oidc-audience=https://gateway.example",
    ]);
    assert!(said.contains("cannot be used with"), "{said}");
}
