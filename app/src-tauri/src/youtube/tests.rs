use super::upload::sleep_cancelable;
use super::*;

#[test]
fn token_refreshed_once_on_401() {
    // 第一次 401 → 強制換新 token 再試一次就成功
    let mut asked = Vec::new();
    let mut calls = Vec::new();
    let r = retry_on_401(
        |force| {
            asked.push(force);
            Ok(if force {
                "new".to_string()
            } else {
                "old".to_string()
            })
        },
        |t| {
            calls.push(t.to_string());
            if t == "old" {
                Err("HTTP 401：invalid".to_string())
            } else {
                Ok(7)
            }
        },
    );
    assert_eq!(r, Ok(7));
    assert_eq!(asked, [false, true]);
    assert_eq!(calls, ["old", "new"]);
    // 不是 401 的錯不重試
    let mut n = 0;
    let r: Result<(), String> = retry_on_401(
        |_| Ok("t".to_string()),
        |_| {
            n += 1;
            Err("HTTP 403：quota".into())
        },
    );
    assert_eq!((r, n), (Err("HTTP 403：quota".to_string()), 1));
    // 新 token 也 401 就回傳錯誤，只重試一次
    let mut n = 0;
    let r: Result<(), String> = retry_on_401(
        |_| Ok("t".to_string()),
        |_| {
            n += 1;
            Err("HTTP 401：x".into())
        },
    );
    assert!(r.is_err() && n == 2);
    // refresh token 本身失效（要重新登入）時直接回傳那個錯
    assert_eq!(
        retry_on_401(
            |_| Err::<String, _>("YouTube 登入已過期".to_string()),
            |_| Ok(1)
        ),
        Err("YouTube 登入已過期".to_string())
    );
}

#[test]
fn url_encoding_round_trip() {
    let s = "4/0AbC-d_e.f~g h+i/j?k=l&m";
    assert_eq!(dec(&enc(s)), s);
    assert_eq!(
        enc("http://127.0.0.1:5000"),
        "http%3A%2F%2F127.0.0.1%3A5000"
    );
    assert_eq!(dec("4%2F0Ab"), "4/0Ab");
}

#[test]
fn cancelable_sleep_exits_immediately_when_canceled() {
    let cancel = AtomicBool::new(true);
    let t = Instant::now();
    assert!(sleep_cancelable(Duration::from_secs(10), &cancel));
    assert!(t.elapsed() < Duration::from_secs(1));
}

#[test]
fn quota_403_gets_plain_reset_hint_and_login_keeps_token() {
    let body = r#"{"error":{"code":403,"message":"The request cannot be completed because you have exceeded your quota.","errors":[{"reason":"quotaExceeded"}]}}"#;
    let msg = format_http_error(403, body);
    assert!(msg.starts_with(QUOTA_EXCEEDED), "{msg}");
    assert!(msg.contains("下午 4 點重置"), "{msg}");

    // 其他 403（非配額）維持原本格式
    let other_403 = r#"{"error":{"code":403,"message":"Forbidden"}}"#;
    assert_eq!(format_http_error(403, other_403), "HTTP 403：Forbidden");

    // 登入時查頻道名若撞到配額滿，不丟掉剛拿到的 token
    assert_eq!(
        resolve_login_channel(Err(msg.clone())),
        Ok((String::new(), Some(msg)))
    );
    assert_eq!(
        resolve_login_channel(Ok("關鍵時刻".to_string())),
        Ok(("關鍵時刻".to_string(), None))
    );
    assert_eq!(
        resolve_login_channel(Err("HTTP 500：boom".to_string())),
        Err("HTTP 500：boom".to_string())
    );

    // 補抓今日必選清單只抓 1 頁（1 點配額），完整載入上限 100 頁
    assert_eq!(playlist_page_limit(true), PLAYLIST_RECENT_PAGES);
    assert_eq!(playlist_page_limit(false), PLAYLIST_MAX_PAGES);
}
