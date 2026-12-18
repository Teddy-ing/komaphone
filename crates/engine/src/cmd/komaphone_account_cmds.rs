//! Hosted account actions. Capabilities never enter journals or drawing replay.
use crate::cmd::komaphone_params::fields;
use crate::commands::CommandSpec;
use crate::{EngineError, Result, Session};
use serde_json::Value;
#[cfg(any(not(target_arch = "wasm32"), test))]
use serde_json::json;

fn error(message: &str) -> EngineError {
    EngineError::Other(message.into())
}
fn available(session: &Session) -> std::result::Result<(), String> {
    if session.rooms.available() { Ok(()) } else { Err("Sign-in requires native room storage".into()) }
}
fn idle(session: &Session) -> std::result::Result<(), String> {
    available(session)?;
    if session.rooms.status.signing_in { Err("Finish or cancel the current sign-in".into()) } else { Ok(()) }
}
fn sign_in(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint", "display_name", "admission"], "account")?;
    let endpoint = match params.get("endpoint") {
        None => "https://komaphone.tedsoftware.org",
        Some(Value::String(endpoint)) if !endpoint.is_empty() && endpoint.len() <= 2048 => endpoint,
        _ => return Err(error("Use a valid HTTPS service address")),
    };
    let label = params.get("display_name").and_then(Value::as_str).ok_or_else(|| error("Enter your display name"))?;
    photocraft_party::validate_label(label, 96, false).map_err(|_| error("Enter a display name of at most 96 bytes"))?;
    let admission = match params.get("admission") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => {
            photocraft_party::protocol::validate_secret(text).map_err(|_| error("The service invitation is invalid"))?;
            Some(text.clone())
        }
        _ => return Err(error("The service invitation is invalid")),
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|_| error("Use a valid HTTPS service address"))?;
        session.room_request(photocraft_room_client::ClientCommand::SignIn { endpoint, display_name: label.into(), admission })?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint, label, admission);
        Err(error("Google sign-in requires the native Windows app"))
    }
}
fn select(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["slot"], "account")?;
    let slot = match params.get("slot") {
        None | Some(Value::Null) => None,
        Some(Value::String(slot)) if slot.len() == 32 && slot.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) => Some(slot.clone()),
        _ => return Err(error("Choose a saved account or a new account")),
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        session.room_request(photocraft_room_client::ClientCommand::SelectAccount { slot })?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, slot);
        Err(error("Account switching requires the native Windows app"))
    }
}
fn relocate(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint", "display_name"], "account")?;
    let endpoint = match params.get("endpoint") {
        None => "https://komaphone.tedsoftware.org",
        Some(Value::String(endpoint)) if !endpoint.is_empty() && endpoint.len() <= 2048 => endpoint,
        _ => return Err(error("Use a valid HTTPS service address")),
    };
    let label = params.get("display_name").and_then(Value::as_str).ok_or_else(|| error("Enter your display name"))?;
    photocraft_party::validate_label(label, 96, false).map_err(|_| error("Enter a display name of at most 96 bytes"))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|_| error("Use a valid HTTPS service address"))?;
        session.room_request(photocraft_room_client::ClientCommand::Relocate { endpoint, display_name: label.into() })?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint, label);
        Err(error("Account migration requires the native Windows app"))
    }
}
fn simple(session: &mut Session, params: &Value, cancel: bool) -> Result<Value> {
    fields(params, &[], "account")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let command = if cancel { photocraft_room_client::ClientCommand::CancelSignIn } else { photocraft_room_client::ClientCommand::SignOut };
        session.room_request(command)?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, cancel);
        Err(error("Account actions require the native Windows app"))
    }
}
fn parse_endpoint(params: &Value) -> Result<&str> {
    match params.get("endpoint") {
        None => Ok("https://komaphone.tedsoftware.org"),
        Some(Value::String(endpoint)) if !endpoint.is_empty() && endpoint.len() <= 2048 => Ok(endpoint),
        _ => Err(error("Use a valid HTTPS service address")),
    }
}
fn parse_local_username(params: &Value) -> Result<String> {
    let raw = params.get("username").and_then(Value::as_str).ok_or_else(|| error("Enter a username"))?;
    photocraft_room_client::local_auth::normalize_username(raw).map_err(|e| error(&e.to_string()))
}
fn parse_local_password<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    let raw = params.get(key).and_then(Value::as_str).ok_or_else(|| error("Enter a password"))?;
    photocraft_room_client::local_auth::validate_password(raw).map_err(|e| error(&e.to_string()))?;
    Ok(raw)
}
fn local_sign_in(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint", "username", "password"], "account")?;
    let endpoint = parse_endpoint(params)?;
    let username = parse_local_username(params)?;
    let password = parse_local_password(params, "password")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|_| error("Use a valid HTTPS service address"))?;
        session.room_request(photocraft_room_client::ClientCommand::LocalSignIn { endpoint, username, password: password.to_owned() })?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint, username, password);
        Err(error("Account sign-in requires the native Windows app"))
    }
}
fn local_register(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint", "username", "password", "display_name", "admission"], "account")?;
    let endpoint = parse_endpoint(params)?;
    let username = parse_local_username(params)?;
    let password = parse_local_password(params, "password")?;
    let label = params.get("display_name").and_then(Value::as_str).ok_or_else(|| error("Enter your display name"))?;
    photocraft_party::validate_label(label, 96, false).map_err(|_| error("Enter a display name of at most 96 bytes"))?;
    let admission = params
        .get("admission")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && photocraft_party::protocol::validate_secret(text).is_ok())
        .ok_or_else(|| error("Enter a valid private service invite code"))?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|_| error("Use a valid HTTPS service address"))?;
        session.room_request(photocraft_room_client::ClientCommand::LocalRegister {
            endpoint,
            username,
            password: password.to_owned(),
            display_name: label.into(),
            admission: admission.into(),
        })?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint, username, password, label, admission);
        Err(error("Account registration requires the native Windows app"))
    }
}
fn local_reset_password(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint", "username", "reset_token", "new_password"], "account")?;
    let endpoint = parse_endpoint(params)?;
    let username = parse_local_username(params)?;
    let reset_token = params
        .get("reset_token")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty() && photocraft_party::protocol::validate_secret(text).is_ok())
        .ok_or_else(|| error("Enter a valid password reset code"))?;
    let new_password = parse_local_password(params, "new_password")?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|_| error("Use a valid HTTPS service address"))?;
        session.room_request(photocraft_room_client::ClientCommand::LocalResetPassword {
            endpoint,
            username,
            reset_token: reset_token.into(),
            new_password: new_password.to_owned(),
        })?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint, username, reset_token, new_password);
        Err(error("Password reset requires the native Windows app"))
    }
}
fn check_auth_config(session: &mut Session, params: &Value) -> Result<Value> {
    fields(params, &["endpoint"], "account")?;
    let endpoint = parse_endpoint(params)?;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let endpoint = photocraft_room_client::normalize_endpoint(endpoint).map_err(|_| error("Use a valid HTTPS service address"))?;
        session.check_auth_config(endpoint)?;
        Ok(json!({"queued":true}))
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (session, endpoint);
        Err(error("Account actions require the native Windows app"))
    }
}
pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: "komaphone.account.relocate",
            label: "Move saved account to hosted service",
            menu: &[],
            shortcut: None,
            params: r#"{"endpoint":string?,"display_name":string}"#,
            enabled: idle,
            run: relocate,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.signIn",
            label: "Sign in with Google",
            menu: &[],
            shortcut: None,
            params: r#"{"endpoint":string?,"display_name":string,"admission":secret?}"#,
            enabled: idle,
            run: sign_in,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.localSignIn",
            label: "Sign in with username",
            menu: &[],
            shortcut: None,
            params: r#"{"endpoint":string?,"username":string,"password":secret}"#,
            enabled: idle,
            run: local_sign_in,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.localRegister",
            label: "Create account with invite code",
            menu: &[],
            shortcut: None,
            params: r#"{"endpoint":string?,"username":string,"password":secret,"display_name":string,"admission":secret}"#,
            enabled: idle,
            run: local_register,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.localResetPassword",
            label: "Reset password with reset code",
            menu: &[],
            shortcut: None,
            params: r#"{"endpoint":string?,"username":string,"reset_token":secret,"new_password":secret}"#,
            enabled: idle,
            run: local_reset_password,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.checkAuthConfig",
            label: "Check service sign-in options",
            menu: &[],
            shortcut: None,
            params: r#"{"endpoint":string?}"#,
            enabled: available,
            run: check_auth_config,
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.cancel",
            label: "Cancel sign-in",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: available,
            run: |s, p| simple(s, p, true),
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.signOut",
            label: "Sign out",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: available,
            run: |s, p| simple(s, p, false),
            journal: false,
        },
        CommandSpec {
            id: "komaphone.account.select",
            label: "Choose account",
            menu: &[],
            shortcut: None,
            params: r#"{"slot":id|null}"#,
            enabled: idle,
            run: select,
            journal: false,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_account_parameters_fail_without_recording_secrets() {
        let mut session = Session::new();
        for command in specs() {
            assert!(!command.journal);
            for bad in [json!(false), json!([]), json!({"unexpected":"secret"})] {
                assert!((command.run)(&mut session, &bad).is_err());
            }
        }
        assert!(sign_in(&mut session, &json!({"display_name":"Test", "admission":"private-value"})).is_err());
        assert!(select(&mut session, &json!({"slot":"../other-account"})).is_err());
        let secret_pw = "super-secret-password-99999";
        let secret_tok = "1".repeat(64);
        for (cmd, bad) in [
            ("komaphone.account.localSignIn", json!({"username":"ab","password":secret_pw})),
            ("komaphone.account.localSignIn", json!({"username":"alice","password":"short"})),
            ("komaphone.account.localSignIn", json!({"username":"alice","password":secret_pw,"extra":1})),
            ("komaphone.account.localRegister", json!({"username":"alice","password":secret_pw,"display_name":"Alice","admission":"not-hex"})),
            ("komaphone.account.localRegister", json!({"username":"bad..name","password":secret_pw,"display_name":"Alice","admission":secret_tok})),
            ("komaphone.account.localResetPassword", json!({"username":"alice","reset_token":"not-hex","new_password":secret_pw})),
            ("komaphone.account.localResetPassword", json!({"username":"alice","reset_token":secret_tok,"new_password":"short"})),
            ("komaphone.account.checkAuthConfig", json!({"endpoint":"ftp://invalid"})),
        ] {
            let err = session.execute(cmd, bad).unwrap_err().to_string();
            assert!(!err.contains(secret_pw), "{cmd} error reflected password: {err}");
            assert!(!err.contains(&secret_tok), "{cmd} error reflected secret token: {err}");
        }
        assert!(session.journal.is_empty());
    }
}
