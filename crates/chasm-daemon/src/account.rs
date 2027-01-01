//! Who a harness is signed in as, read from the files the harness itself
//! keeps its login in, for the usage meters' tooltips. Only the email
//! address and plan name are taken; tokens are never kept or logged.

use std::collections::BTreeMap;
use std::path::PathBuf;

use base64::Engine as _;
use chasm_protocol::Account;
use serde_json::Value;

/// The file Claude keeps its account in for a child with `env`:
/// `.claude.json` in `$CLAUDE_CONFIG_DIR` where that is set, else in the
/// home directory.
pub fn claude_config_file(env: &BTreeMap<String, String>) -> PathBuf {
    let dir = env
        .get(chasm_model::Harness::CLAUDE_CONFIG_ENV)
        .filter(|d| !d.is_empty())
        .or_else(|| env.get("HOME").filter(|d| !d.is_empty()))
        .map_or_else(|| PathBuf::from("/"), PathBuf::from);
    dir.join(".claude.json")
}

/// The account in Claude's config file at `path`.
pub fn claude(path: &std::path::Path) -> Option<Account> {
    claude_of(&std::fs::read_to_string(path).ok()?)
}

/// The account Claude's config JSON `body` names: its `oauthAccount`'s
/// `emailAddress` and `planDisplayName`. A login by API key has none.
pub fn claude_of(body: &str) -> Option<Account> {
    let v: Value = serde_json::from_str(body).ok()?;
    let account = &v["oauthAccount"];
    Some(Account {
        email: non_empty(&account["emailAddress"])?,
        plan: non_empty(&account["planDisplayName"]),
    })
}

/// The account in Codex's `auth.json` under its home in `env`.
pub fn codex(env: &BTreeMap<String, String>) -> Option<Account> {
    let path = crate::harness::codex_home(env).join("auth.json");
    codex_of(&std::fs::read_to_string(path).ok()?)
}

/// The account Codex's `auth.json` `body` names, from the claims of its
/// ChatGPT login's ID token: `email` (or the profile claim's), and the
/// plan in `https://api.openai.com/auth`'s `chatgpt_plan_type`. A login
/// by API key has no ID token, and so none.
pub fn codex_of(body: &str) -> Option<Account> {
    let v: Value = serde_json::from_str(body).ok()?;
    let jwt = v["tokens"]["id_token"].as_str()?;
    let payload = jwt.split('.').nth(1)?;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    let email = non_empty(&claims["email"])
        .or_else(|| non_empty(&claims["https://api.openai.com/profile"]["email"]))?;
    let plan = claims["https://api.openai.com/auth"]["chatgpt_plan_type"]
        .as_str()
        .and_then(codex_plan);
    Some(Account { email, plan })
}

/// The name of a ChatGPT plan type; `None` for one Chasm doesn't know, as
/// its raw value may not read as a name.
fn codex_plan(raw: &str) -> Option<String> {
    let name = match raw {
        "free" => "Free",
        "go" => "Go",
        "plus" => "Plus",
        "pro" | "prolite" | "promax" => "Pro",
        "team" => "Team",
        "business" => "Business",
        "enterprise" => "Enterprise",
        "edu" => "Edu",
        _ => return None,
    };
    Some(name.to_owned())
}

/// The account in agy's stored login JSON `login`: its `id_token_email`.
/// Antigravity names no plan there.
pub fn agy_of(login: &Value) -> Option<Account> {
    Some(Account {
        email: non_empty(&login["id_token_email"])?,
        plan: None,
    })
}

fn non_empty(v: &Value) -> Option<String> {
    (v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
