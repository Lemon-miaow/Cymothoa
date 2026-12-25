use std::time::{SystemTime, UNIX_EPOCH};

use control::{AlbumAction, AlbumTarget, ControlReply, ErrorCode};
use serde_json::{Value, json};

use crate::ext_chat_tools::json_reply;
use crate::ext_commands::{ExtCtx, err, svc_value};

const ALBUM_LIST_SEQ: u32 = 3331;
const FEED_COMMENT_COUNT: u32 = 20;
const COMMENT_SCENE: u32 = 2;
const LIKE_OP: u32 = 2;
const UNLIKE_OP: u32 = 1;

pub(crate) async fn execute_album_action(ctx: &ExtCtx<'_>, action: AlbumAction) -> ControlReply {
    let reply = match action {
        AlbumAction::List {
            group_id,
            attach_info,
        } => {
            let req = json!({
                "qun_id": group_id.to_string(), "attach_info": attach_info, "seq": ALBUM_LIST_SEQ,
                "request_time_line": { "request_invoke_time": "0" },
            });
            let page = album_query(ctx, "getAlbumList", req).await;
            page.and_then(|page| album_page(&page))
        }
        AlbumAction::MediaList {
            group_id,
            album_id,
            attach_info,
        } => {
            let req = json!({
                "qun_id": group_id.to_string(), "attach_info": attach_info, "seq": 0,
                "request_time_line": { "request_invoke_time": "0" },
                "album_id": album_id, "lloc": "", "batch_id": "",
            });
            album_query(ctx, "getMediaList", req).await
        }
        AlbumAction::DeleteMedia {
            group_id,
            album_id,
            lloc,
        } => {
            let qun_id = group_id.to_string();
            let args = vec![
                json!(request_seq()),
                json!(qun_id),
                json!(album_id),
                json!([lloc]),
                json!([]),
            ];
            album_call(ctx, "deleteMedias", args).await
        }
        other => self_album_action(ctx, other).await,
    };
    json_reply(reply)
}

fn album_page(page: &Value) -> Result<Value, ControlReply> {
    if !page["album_list"].is_array() {
        return Err(err(
            ErrorCode::HostRejected,
            "the host returned no album_list",
        ));
    }
    Ok(json!({
        "album_list": page["album_list"],
        "attach_info": page["attach_info"],
        "has_more": page["has_more"],
    }))
}

async fn self_album_action(ctx: &ExtCtx<'_>, action: AlbumAction) -> Result<Value, ControlReply> {
    let uin = ctx
        .self_uin
        .ok_or_else(|| err(ErrorCode::NotReady, "account not logged in"))?
        .to_string();
    match action {
        AlbumAction::Like {
            group_id,
            album_id,
            batch_id,
            lloc,
            like,
        } => {
            let target = LikeTarget {
                qun_id: group_id.to_string(),
                album_id,
                batch_id,
                lloc: lloc.filter(|l| !l.is_empty()),
            };
            album_call(ctx, "doQunLike", like_args(&target, &uin, like)).await
        }
        AlbumAction::Comment {
            group_id,
            album_id,
            target,
            content,
        } => {
            comment(
                ctx,
                &group_id.to_string(),
                &album_id,
                target,
                &uin,
                &content,
            )
            .await
        }
        _ => Err(err(ErrorCode::Internal, "album action already handled")),
    }
}

struct LikeTarget {
    qun_id: String,
    album_id: String,
    batch_id: String,
    lloc: Option<String>,
}

fn like_args(target: &LikeTarget, uin: &str, like: bool) -> Vec<Value> {
    let LikeTarget {
        qun_id,
        album_id,
        batch_id,
        lloc,
    } = target;
    let batch_key = format!("421_1_0_{qun_id}|{album_id}|{batch_id}");
    let id = match lloc {
        Some(lloc) => format!("{batch_key}^||^421_1_0_{qun_id}|{album_id}|{lloc}^||^0"),
        None => batch_key,
    };
    let publish = json!({
        "cell_common": { "time": now_millis(), "feed_id": format!("422_0_{batch_id}") },
        "cell_user_info": { "user": { "uin": uin } },
        "cell_media": { "album_id": album_id, "batch_id": batch_id },
        "cell_qun_info": { "qun_id": qun_id },
    });
    let (op, status) = if like { (LIKE_OP, 0) } else { (UNLIKE_OP, 1) };
    vec![
        json!(request_seq()),
        ext_info(),
        json!(op),
        json!({ "id": id, "status": status }),
        publish,
    ]
}

async fn comment(
    ctx: &ExtCtx<'_>,
    qun_id: &str,
    album_id: &str,
    target: AlbumTarget,
    uin: &str,
    content: &str,
) -> Result<Value, ControlReply> {
    let seq = request_seq();
    let feed = match target {
        AlbumTarget::Media { lloc, batch_id } => json!({
            "cell_common": { "time": "" },
            "cell_user_info": { "user": { "uin": uin } },
            "cell_media": { "album_id": album_id, "batch_id": batch_id, "media_items": [{ "image": { "lloc": lloc } }] },
        }),
        AlbumTarget::Batch { batch_id } => {
            batch_feed(ctx, qun_id, album_id, &batch_id, seq).await?
        }
    };
    let reply = json!({
        "client_key": now_millis() * 1000,
        "content": [{ "type": 0, "content": content, "who": 0, "uid": "", "name": "", "url": "" }],
        "user": { "uin": uin },
        "like": { "id": "", "count": 0, "status": 0 },
    });
    let args = vec![
        json!(seq),
        ext_info(),
        json!(qun_id),
        json!(COMMENT_SCENE),
        feed,
        reply,
    ];
    let result = album_call(ctx, "doQunComment", args).await?;
    let id = result.pointer("/comment/id").and_then(Value::as_str);
    if id.is_none_or(str::is_empty) {
        return Err(err(
            ErrorCode::HostRejected,
            "the host returned no comment id",
        ));
    }
    Ok(result)
}

/// A batch comment needs the server's own feed record, including its uploader.
async fn batch_feed(
    ctx: &ExtCtx<'_>,
    qun_id: &str,
    album_id: &str,
    batch_id: &str,
    seq: u64,
) -> Result<Value, ControlReply> {
    let req = json!({
        "seq": seq, "request_time_line": { "request_invoke_time": "0" }, "ext_info": ext_info(),
        "qun_id": qun_id, "feed_id": "", "comment_count": FEED_COMMENT_COUNT, "attach_info": "",
        "album_id": album_id, "batch_id": batch_id, "lloc": "",
    });
    let detail = album_query(ctx, "getQunFeedDetail", req).await?;
    let feed = detail.pointer("/feed/feed").cloned().unwrap_or_default();
    let complete = feed
        .pointer("/cell_common/feed_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
        && feed.pointer("/cell_user_info/user").is_some()
        && feed.get("cell_media").is_some();
    if complete {
        Ok(feed)
    } else {
        Err(err(
            ErrorCode::HostRejected,
            "the host returned no feed for this upload batch",
        ))
    }
}

async fn album_call(
    ctx: &ExtCtx<'_>,
    method: &str,
    args: Vec<Value>,
) -> Result<Value, ControlReply> {
    let raw = svc_value(ctx.bridge, "album", method, args).await?;
    album_response(raw)
}

/// Queries always wrap their payload in `response`, while edits may answer bare.
async fn album_query(ctx: &ExtCtx<'_>, method: &str, req: Value) -> Result<Value, ControlReply> {
    let raw = svc_value(ctx.bridge, "album", method, vec![req]).await?;
    if raw.get("response").is_none() {
        return Err(err(
            ErrorCode::HostRejected,
            format!("album.{method} returned no response"),
        ));
    }
    album_response(raw)
}

/// The wrapped payload carries its own `result`, which reports album failures.
fn album_response(raw: Value) -> Result<Value, ControlReply> {
    let response = match raw {
        Value::Object(mut map) if map.contains_key("response") => {
            map.remove("response").unwrap_or_default()
        }
        other => other,
    };
    match response.get("result").and_then(Value::as_i64) {
        Some(0) => Ok(response),
        Some(code) => {
            let reason = response
                .get("errMs")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Err(err(
                ErrorCode::HostRejected,
                format!("album call failed: {code} {reason}"),
            ))
        }
        None => Err(err(
            ErrorCode::HostRejected,
            "the host returned no album result",
        )),
    }
}

fn ext_info() -> Value {
    json!({ "map_info": [], "map_bytes_info": [], "map_user_account": [] })
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

fn request_seq() -> u64 {
    1000 + now_millis() % 9000
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext_chat_tools::tests::Fixture;

    #[test]
    fn photo_likes_name_both_the_batch_and_the_photo() {
        let target = LikeTarget {
            qun_id: "9".into(),
            album_id: "a".into(),
            batch_id: "b".into(),
            lloc: Some("p".into()),
        };
        let args = like_args(&target, "1", false);
        assert_eq!(args[2], json!(UNLIKE_OP));
        assert_eq!(
            args[3],
            json!({ "id": "421_1_0_9|a|b^||^421_1_0_9|a|p^||^0", "status": 1 })
        );
        assert_eq!(args[4]["cell_common"]["feed_id"], json!("422_0_b"));
    }

    #[test]
    fn nested_album_failures_are_errors() {
        let failed = json!({ "response": { "result": 5, "errMs": "no" } });
        assert!(album_response(failed).is_err());
        assert!(album_response(json!({ "arg0": { "result": 5 } })).is_err());
        let ok = json!({ "response": { "result": 0, "album_list": [] } });
        assert_eq!(album_response(ok).expect("ok")["album_list"], json!([]));
    }

    fn positional_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getAlbumList" => json!({ "response": { "result": 0, "albumList": [] } }),
            _ => json!({ "result": 0, "errMsg": "", "arg2": { "result": 5 } }),
        }
    }

    #[tokio::test]
    async fn album_queries_without_their_named_payload_are_errors() {
        let fx = Fixture::new("album_positional", positional_host).await;
        let list = AlbumAction::List {
            group_id: 900,
            attach_info: String::new(),
        };
        let media = AlbumAction::MediaList {
            group_id: 900,
            album_id: "a".into(),
            attach_info: String::new(),
        };
        for action in [list, media] {
            let reply = execute_album_action(&fx.ctx(), action).await;
            assert!(
                matches!(
                    reply,
                    ControlReply::Err {
                        code: ErrorCode::HostRejected,
                        ..
                    }
                ),
                "{reply:?}"
            );
        }
        fx.finish();
    }

    fn album_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getQunFeedDetail" => json!({ "response": { "result": 0, "feed": { "feed": {
                "cell_common": { "feed_id": "f1" }, "cell_user_info": { "user": { "uin": "42" } },
                "cell_media": { "album_id": "a" } } } } }),
            "doQunComment" => json!({ "result": 0, "comment": { "id": "" } }),
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn batch_comments_use_the_server_feed_and_need_a_comment_id() {
        let fx = Fixture::new("album_comment", album_host).await;
        let action = AlbumAction::Comment {
            group_id: 900,
            album_id: "a".into(),
            target: AlbumTarget::Batch {
                batch_id: "b".into(),
            },
            content: "nice".into(),
        };
        let reply = execute_album_action(&fx.ctx(), action).await;
        assert!(
            matches!(
                reply,
                ControlReply::Err {
                    code: ErrorCode::HostRejected,
                    ..
                }
            ),
            "{reply:?}"
        );
        let calls = fx.calls();
        let (name, args) = calls.last().expect("comment call");
        assert_eq!(name, "doQunComment");
        assert_eq!(args[4]["cell_user_info"]["user"]["uin"], json!("42"));
        assert_eq!(args[5]["content"][0]["content"], json!("nice"));
        fx.finish();
    }
}
