use control::ControlClient;
use serde_json::{Value, json};

use super::{OneBotResponse, ReplyStyle, TargetKind, dispatch_action, param_bool};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
    style: &ReplyStyle,
) -> Option<OneBotResponse> {
    if action != ".handle_quick_operation" {
        return None;
    }
    let context = params.get("context").filter(|v| v.is_object());
    let operation = params.get("operation").filter(|v| v.is_object());
    let (Some(context), Some(operation)) = (context, operation) else {
        return Some(OneBotResponse::err(1400, "missing context or operation"));
    };
    Some(run_quick_operation(client, context, operation, style).await)
}

/// Carries out an event's quick operation through the ordinary actions, stopping at the first failure.
pub async fn run_quick_operation(
    client: &ControlClient,
    context: &Value,
    operation: &Value,
    style: &ReplyStyle,
) -> OneBotResponse {
    for (action, params) in quick_steps(context, operation) {
        let resp = Box::pin(dispatch_action(client, action, &params, style)).await;
        if resp.retcode != 0 {
            return resp;
        }
    }
    OneBotResponse::ok(Value::Null)
}

fn quick_steps(context: &Value, op: &Value) -> Vec<(&'static str, Value)> {
    match context["post_type"].as_str() {
        Some("message") => message_steps(context, op),
        Some("request") => request_step(context, op).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn message_steps(ctx: &Value, op: &Value) -> Vec<(&'static str, Value)> {
    let target = match ctx["message_type"].as_str() {
        Some("group") => TargetKind::Group,
        _ => TargetKind::Private,
    };
    let mut steps = Vec::new();
    if let Some(reply) = op.get("reply").filter(|r| !is_blank(r)) {
        steps.push(("send_msg", reply_params(ctx, op, reply, target)));
    }
    if matches!(target, TargetKind::Private) {
        return steps;
    }
    let (group_id, user_id) = (&ctx["group_id"], &ctx["user_id"]);
    if param_bool(op, "delete", false) {
        steps.push(("delete_msg", json!({ "message_id": ctx["message_id"] })));
    }
    if param_bool(op, "kick", false) {
        let params =
            json!({ "group_id": group_id, "user_id": user_id, "reject_add_request": false });
        steps.push(("set_group_kick", params));
    } else if param_bool(op, "ban", false) {
        let params =
            json!({ "group_id": group_id, "user_id": user_id, "duration": op["ban_duration"] });
        steps.push(("set_group_ban", params));
    }
    steps
}

fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

/// Group replies quote the triggering message and mention its sender only when `at_sender` is set.
fn group_prefix(ctx: &Value, op: &Value) -> Vec<Value> {
    let mut prefix = Vec::new();
    if let Some(id) = id_text(&ctx["message_id"]) {
        prefix.push(json!({ "type": "reply", "data": { "id": id } }));
    }
    if let Some(qq) = id_text(&ctx["user_id"]).filter(|_| param_bool(op, "at_sender", false)) {
        prefix.push(json!({ "type": "at", "data": { "qq": qq } }));
    }
    prefix
}

/// A private context carries `group_id` only for a temp session, which is reached through that group.
fn reply_params(ctx: &Value, op: &Value, reply: &Value, target: TargetKind) -> Value {
    let auto_escape = param_bool(op, "auto_escape", false);
    let (message_type, prefix) = match target {
        TargetKind::Group => ("group", group_prefix(ctx, op)),
        TargetKind::Private => ("private", Vec::new()),
    };
    let message = match reply {
        _ if prefix.is_empty() => reply.clone(),
        Value::String(text) if !auto_escape => {
            Value::String(format!("{}{text}", cq_prefix(&prefix)))
        }
        Value::String(text) => with_prefix(
            prefix,
            json!([{ "type": "text", "data": { "text": text } }]),
        ),
        Value::Array(_) => with_prefix(prefix, reply.clone()),
        single => with_prefix(prefix, json!([single])),
    };
    json!({
        "message_type": message_type,
        "user_id": ctx["user_id"],
        "group_id": ctx["group_id"],
        "message": message,
        "auto_escape": auto_escape,
    })
}

fn with_prefix(mut prefix: Vec<Value>, rest: Value) -> Value {
    if let Value::Array(items) = rest {
        prefix.extend(items);
    }
    Value::Array(prefix)
}

fn cq_prefix(prefix: &[Value]) -> String {
    prefix
        .iter()
        .map(|seg| match seg["type"].as_str() {
            Some("reply") => format!(
                "[CQ:reply,id={}]",
                seg["data"]["id"].as_str().unwrap_or_default()
            ),
            _ => format!(
                "[CQ:at,qq={}]",
                seg["data"]["qq"].as_str().unwrap_or_default()
            ),
        })
        .collect()
}

/// Numeric ids only, so they can sit inside CQ codes without escaping.
fn id_text(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit() || b == b'-') => {
            Some(s.clone())
        }
        _ => None,
    }
}

fn request_step(ctx: &Value, op: &Value) -> Option<(&'static str, Value)> {
    let approve = op.get("approve").filter(|v| !is_blank(v))?;
    match ctx["request_type"].as_str()? {
        "friend" => Some((
            "set_friend_add_request",
            json!({ "flag": ctx["flag"], "approve": approve, "remark": op["remark"] }),
        )),
        "group" => Some((
            "set_group_add_request",
            json!({ "flag": ctx["flag"], "sub_type": ctx["sub_type"], "approve": approve, "reason": op["reason"] }),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group_message() -> Value {
        json!({ "post_type": "message", "message_type": "group", "message_id": 42, "group_id": 9, "user_id": 5 })
    }

    #[test]
    fn group_replies_quote_mention_and_then_moderate() {
        let op = json!({
            "reply": "hi", "at_sender": true, "delete": true, "ban": true, "ban_duration": 60
        });
        let steps = quick_steps(&group_message(), &op);
        let names: Vec<&str> = steps.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["send_msg", "delete_msg", "set_group_ban"]);
        assert_eq!(steps[0].1["message"], "[CQ:reply,id=42][CQ:at,qq=5]hi");
        assert_eq!(steps[0].1["group_id"], 9);
        assert_eq!(steps[2].1["duration"], 60);
        let escaped = quick_steps(
            &group_message(),
            &json!({ "reply": "[x]", "auto_escape": true }),
        );
        assert_eq!(
            escaped[0].1["message"][1],
            json!({ "type": "text", "data": { "text": "[x]" } })
        );
    }

    #[test]
    fn private_replies_pass_through_and_ignore_group_moderation() {
        let ctx = json!({ "post_type": "message", "message_type": "private", "message_id": 1, "user_id": 5 });
        let steps = quick_steps(
            &ctx,
            &json!({ "reply": [{ "type": "text", "data": { "text": "a" } }], "kick": true }),
        );
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].1["message"][0]["data"]["text"], "a");
        assert_eq!(steps[0].1["message_type"], "private");
    }

    #[test]
    fn temp_session_replies_carry_the_source_group() {
        let ctx = json!({
            "post_type": "message", "message_type": "private", "sub_type": "group",
            "message_id": 1, "user_id": 5, "group_id": 9
        });
        let steps = quick_steps(&ctx, &json!({ "reply": "hi" }));
        assert_eq!(steps[0].1["message_type"], "private");
        assert_eq!(steps[0].1["user_id"], 5);
        assert_eq!(steps[0].1["group_id"], 9);
    }

    #[test]
    fn a_blank_reply_sends_nothing_and_still_moderates() {
        for reply in [json!(""), json!([]), Value::Null] {
            let steps = quick_steps(&group_message(), &json!({ "reply": reply, "delete": true }));
            assert_eq!(steps, vec![("delete_msg", json!({ "message_id": 42 }))]);
        }
    }

    #[test]
    fn requests_are_settled_only_when_approve_is_given() {
        let ctx = json!({ "post_type": "request", "request_type": "group", "sub_type": "invite", "flag": "f" });
        assert!(quick_steps(&ctx, &json!({ "reason": "no" })).is_empty());
        assert!(quick_steps(&ctx, &json!({ "approve": "" })).is_empty());
        let steps = quick_steps(&ctx, &json!({ "approve": false, "reason": "no" }));
        let expected =
            json!({ "flag": "f", "sub_type": "invite", "approve": false, "reason": "no" });
        assert_eq!(steps, vec![("set_group_add_request", expected)]);
        let heartbeat = json!({ "post_type": "meta_event" });
        assert!(quick_steps(&heartbeat, &json!({ "reply": "x" })).is_empty());
    }

    #[test]
    fn untrusted_ids_never_reach_a_cq_code() {
        let mut ctx = group_message();
        ctx["message_id"] = json!("1],[CQ:face,id=1");
        let steps = quick_steps(&ctx, &json!({ "reply": "hi" }));
        assert_eq!(steps[0].1["message"], "hi");
    }
}
