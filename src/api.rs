use std::time::Duration;

use crate::models::{ApiResponse, AuthPayload, PublicUser};

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout(Duration::from_secs(12))
        .build()
}

fn normalize_base(base: &str) -> String {
    base.trim().trim_end_matches('/').to_string()
}

fn parse_response<T: for<'de> serde::Deserialize<'de>>(
    res: Result<ureq::Response, ureq::Error>,
) -> Result<T, String> {
    match res {
        Ok(resp) => {
            let body: ApiResponse<T> = resp
                .into_json()
                .map_err(|e| format!("响应解析失败：{e}"))?;
            if body.ok {
                body.data.ok_or_else(|| "响应数据为空".to_string())
            } else {
                Err(body
                    .error
                    .map(|e| e.message)
                    .unwrap_or_else(|| "请求失败".to_string()))
            }
        }
        Err(ureq::Error::Status(_, resp)) => {
            if let Ok(body) = resp.into_json::<ApiResponse<serde_json::Value>>() {
                if let Some(err) = body.error {
                    return Err(err.message);
                }
            }
            Err("服务器返回错误状态".to_string())
        }
        Err(ureq::Error::Transport(t)) => Err(format!("无法连接服务器：{t}")),
    }
}

pub fn register(
    base_url: &str,
    username: &str,
    password: &str,
    display_name: &str,
) -> Result<AuthPayload, String> {
    let url = format!("{}/api/auth/register", normalize_base(base_url));
    let body = serde_json::json!({
        "username": username,
        "password": password,
        "display_name": if display_name.trim().is_empty() { serde_json::Value::Null } else { serde_json::Value::String(display_name.trim().to_string()) },
    });
    let res = agent().post(&url).send_json(body);
    parse_response(res)
}

pub fn login(base_url: &str, username: &str, password: &str) -> Result<AuthPayload, String> {
    let url = format!("{}/api/auth/login", normalize_base(base_url));
    let res = agent().post(&url).send_json(serde_json::json!({
        "username": username,
        "password": password,
    }));
    parse_response(res)
}

pub fn fetch_me(base_url: &str, token: &str) -> Result<PublicUser, String> {
    let url = format!("{}/api/auth/me", normalize_base(base_url));
    let res = agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .call();
    parse_response(res)
}

pub fn logout(base_url: &str, token: &str) -> Result<(), String> {
    let url = format!("{}/api/auth/logout", normalize_base(base_url));
    let res = agent()
        .post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .call();
    let _: serde_json::Value = parse_response(res)?;
    Ok(())
}
