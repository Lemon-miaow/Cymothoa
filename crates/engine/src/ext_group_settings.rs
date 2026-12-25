use std::sync::LazyLock;

use control::{
    ControlData, ControlReply, ErrorCode, GroupSettingAction, InvitePolicy, ManagementChange,
};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::ext_commands::{ExtCtx, err, svc_ack, svc_value};
use crate::ext_normalize::normalize_group_info;
use crate::identity::resolve_uin_to_uid;
use crate::media::{relay_staged_file, stage_single_file};

/// Full request shapes the host's group modify calls expect, with every field cleared.
static TEMPLATES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("group_templates.json")).unwrap_or(Value::Null)
});

/// Each change rewrites a whole flag word, so the next one must read what it left.
static MANAGEMENT_GATE: Mutex<()> = Mutex::const_new(());

const MEMBER_INVITE_MASK: i64 = 0x0610_0000;
const UPLOAD_ALBUM_FLAG: i64 = 0x1;
const CREATE_GROUP_FLAG: i64 = 0x8000;
const TEMPORARY_SESSION_FLAG: i64 = 0x1_0000;
const RECENT_HISTORY_FLAG: i64 = 0x4;
const SETTING_OP: u32 = 0;
const PERMISSION_OP: u32 = 8;
const QUESTION_WITH_ANSWER: u32 = 4;
const QUESTION_FOR_ADMIN: u32 = 5;

pub(crate) async fn execute_group_setting(
    ctx: &ExtCtx<'_>,
    action: GroupSettingAction,
) -> ControlReply {
    match action {
        GroupSettingAction::GetDetailInfo { group_id } => detail_info(ctx, group_id).await,
        GroupSettingAction::KickMembers {
            group_id,
            user_ids,
            reject_add_request,
        } => kick_members(ctx, group_id, &user_ids, reject_add_request).await,
        GroupSettingAction::SetPortrait { group_id, file } => {
            set_portrait(ctx, group_id, &file).await
        }
        GroupSettingAction::GetShareLink {
            group_id,
            short_url,
            src_id,
            additional_param,
        } => {
            let req = json!({
                "groupCode": group_id.to_string(), "srcId": src_id,
                "needShortUrl": short_url, "additionalParam": additional_param,
            });
            share_link(ctx, req).await
        }
        other => execute_detail_change(ctx, other).await,
    }
}

async fn execute_detail_change(ctx: &ExtCtx<'_>, action: GroupSettingAction) -> ControlReply {
    match action {
        GroupSettingAction::SetAddOption {
            group_id,
            add_type,
            question,
            answer,
        } => {
            let change = add_option_change(add_type, question, answer);
            modify_detail(ctx, group_id, change).await
        }
        GroupSettingAction::SetSearch {
            group_id,
            no_code_finger_open,
            no_finger_open,
        } => {
            let fields = [
                ("noCodeFingerOpenFlag", no_code_finger_open),
                ("noFingerOpenFlag", no_finger_open),
            ];
            modify_detail(ctx, group_id, chosen_fields("search", &fields)).await
        }
        GroupSettingAction::SetRobotAddOption {
            group_id,
            member_switch,
            member_examine,
        } => {
            let fields = [
                ("inviteRobotMemberSwitch", member_switch),
                ("inviteRobotMemberExamine", member_examine),
            ];
            let args = ext_args(group_id, &fields);
            svc_ack(ctx.bridge, "group", "modifyGroupExtInfoV2", args).await
        }
        GroupSettingAction::SetManagement { group_id, change } => {
            management(ctx, group_id, &change).await
        }
        _ => err(ErrorCode::Internal, "group setting already handled"),
    }
}

/// One `modifyGroupDetailInfoV2` call: the fields to mark changed and their new values.
#[derive(Debug, PartialEq)]
struct DetailChange {
    setting: &'static str,
    filter: Value,
    modify: Value,
    op: u32,
}

fn add_option_change(add_type: u32, question: String, answer: String) -> DetailChange {
    let mut change = DetailChange {
        setting: "add_option",
        filter: json!({ "addOption": 1 }),
        modify: json!({ "addOption": add_type }),
        op: SETTING_OP,
    };
    if matches!(add_type, QUESTION_WITH_ANSWER | QUESTION_FOR_ADMIN) {
        let answered = add_type == QUESTION_WITH_ANSWER;
        change.filter["groupQuestion"] = json!(1);
        change.filter["groupAnswer"] = json!(u8::from(answered));
        change.modify["groupQuestion"] = json!(question);
        change.modify["groupAnswer"] = json!(if answered { answer } else { String::new() });
    }
    change
}

fn chosen_fields(setting: &'static str, fields: &[(&str, Option<u32>)]) -> DetailChange {
    let mut change = DetailChange {
        setting,
        filter: json!({}),
        modify: json!({}),
        op: SETTING_OP,
    };
    for (key, value) in fields {
        if let Some(value) = value {
            change.filter[*key] = json!(1);
            change.modify[*key] = json!(value);
        }
    }
    change
}

fn detail_param(group_id: u64, change: &DetailChange) -> Value {
    let mut param = TEMPLATES["detail"].clone();
    param["groupCode"] = json!(group_id.to_string());
    overlay(&mut param["filter"], &change.filter);
    overlay(&mut param["modifyInfo"], &change.modify);
    param
}

fn ext_args(group_id: u64, fields: &[(&str, Option<u32>)]) -> Vec<Value> {
    let mut info = TEMPLATES["ext"].clone();
    info["groupCode"] = json!(group_id.to_string());
    let mut filter = TEMPLATES["extFilter"].clone();
    for (key, value) in fields {
        if let Some(value) = value {
            info["extInfo"][*key] = json!(value);
            filter[*key] = json!(1);
        }
    }
    vec![info, filter]
}

fn overlay(base: &mut Value, patch: &Value) {
    if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
        base.extend(patch.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

async fn modify_detail(ctx: &ExtCtx<'_>, group_id: u64, change: DetailChange) -> ControlReply {
    let args = vec![detail_param(group_id, &change), json!(change.op)];
    svc_ack(ctx.bridge, "group", "modifyGroupDetailInfoV2", args).await
}

async fn management(ctx: &ExtCtx<'_>, group_id: u64, change: &ManagementChange) -> ControlReply {
    let _turn = MANAGEMENT_GATE.lock().await;
    let raw = match group_detail(ctx, group_id).await {
        Ok(raw) => raw,
        Err(failure) => return failure,
    };
    let detail = raw.get("detail").cloned().unwrap_or_default();
    let changes = match management_changes(&detail, change) {
        Ok(changes) => changes,
        Err(reason) => return err(ErrorCode::HostRejected, reason),
    };
    let mut applied: Vec<&str> = Vec::new();
    for change in changes {
        let args = vec![detail_param(group_id, &change), json!(change.op)];
        if let Err(failure) = svc_value(ctx.bridge, "group", "modifyGroupDetailInfoV2", args).await
        {
            return with_applied(failure, change.setting, &applied);
        }
        applied.push(change.setting);
    }
    ControlReply::Ok(ControlData::Ack)
}

fn with_applied(failure: ControlReply, setting: &str, applied: &[&str]) -> ControlReply {
    match failure {
        ControlReply::Err { code, message } if !applied.is_empty() => err(
            code,
            format!(
                "{setting}: {message}; already applied: {}",
                applied.join(", ")
            ),
        ),
        ControlReply::Err { code, message } => err(code, format!("{setting}: {message}")),
        other => other,
    }
}

/// Builds the host calls for a management switch on top of the group's current flags.
fn management_changes(
    detail: &Value,
    change: &ManagementChange,
) -> Result<Vec<DetailChange>, String> {
    match change {
        ManagementChange::MemberInvite { policy } => {
            let current = current_flag(detail, "privilegeFlag")?;
            Ok(vec![invite_change(current, *policy)])
        }
        ManagementChange::NewMemberHistory { visible } => {
            let current = current_flag(detail, "groupFlagExt4")?;
            let bits = if *visible { RECENT_HISTORY_FLAG } else { 0 };
            let next = merge_masked(current, bits, RECENT_HISTORY_FLAG);
            let change = DetailChange {
                setting: "new_members_see_recent_history",
                filter: json!({ "groupFlagExt4": 1, "groupFlagExt4Mask": 1 }),
                modify: json!({ "groupFlagExt4": next, "groupFlagExt4Mask": RECENT_HISTORY_FLAG }),
                op: SETTING_OP,
            };
            Ok((next != current).then_some(change).into_iter().collect())
        }
        ManagementChange::MemberPermissions {
            upload_album,
            temporary_session,
            create_group,
        } => {
            let switches = [
                (
                    "allow_member_upload_album",
                    *upload_album,
                    UPLOAD_ALBUM_FLAG,
                ),
                (
                    "allow_member_temporary_session",
                    *temporary_session,
                    TEMPORARY_SESSION_FLAG,
                ),
                (
                    "allow_member_create_group",
                    *create_group,
                    CREATE_GROUP_FLAG,
                ),
            ];
            Ok(permission_changes(
                current_flag(detail, "privilegeFlag")?,
                &switches,
            ))
        }
    }
}

fn invite_change(current: i64, policy: InvitePolicy) -> DetailChange {
    let next = merge_masked(current, invite_bits(policy), MEMBER_INVITE_MASK);
    DetailChange {
        setting: "member_invite",
        filter: json!({ "allowMemberInvite": 1, "appPrivilegeFlag": 1, "appPrivilegeMask": 1 }),
        modify: json!({
            "allowMemberInvite": u8::from(policy != InvitePolicy::Disabled),
            "appPrivilegeFlag": next, "appPrivilegeMask": MEMBER_INVITE_MASK,
        }),
        op: SETTING_OP,
    }
}

/// A set permission bit forbids the feature, and unchanged switches are skipped.
fn permission_changes(
    mut current: i64,
    switches: &[(&'static str, Option<bool>, i64)],
) -> Vec<DetailChange> {
    let mut out = Vec::new();
    for &(setting, allow, flag) in switches {
        let Some(allow) = allow else { continue };
        let next = merge_masked(current, if allow { 0 } else { flag }, flag);
        if next == current {
            continue;
        }
        current = next;
        out.push(DetailChange {
            setting,
            filter: json!({ "appPrivilegeFlag": 1, "appPrivilegeMask": 1 }),
            modify: json!({ "appPrivilegeFlag": next, "appPrivilegeMask": flag }),
            op: PERMISSION_OP,
        });
    }
    out
}

fn invite_bits(policy: InvitePolicy) -> i64 {
    match policy {
        InvitePolicy::Disabled => 0x0400_0000,
        InvitePolicy::RequireApproval => 0,
        InvitePolicy::NoApproval => 0x0010_0000,
        InvitePolicy::NoApprovalUnder100 => 0x0200_0000,
    }
}

fn merge_masked(current: i64, requested: i64, mask: i64) -> i64 {
    (current & !mask) | (requested & mask)
}

/// The host rebuilds the whole flag word from the request, so an unknown current value is fatal.
fn current_flag(detail: &Value, key: &str) -> Result<i64, String> {
    detail.get(key).and_then(flag_value).ok_or_else(|| {
        format!("the host did not report the group's current {key}, so it cannot be changed safely")
    })
}

fn flag_value(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

async fn group_detail(ctx: &ExtCtx<'_>, group_id: u64) -> Result<Value, ControlReply> {
    let args = vec![json!(group_id.to_string())];
    let raw = svc_value(ctx.bridge, "helper", "getGroupDetail", args).await?;
    let known = ["summary", "detail"]
        .iter()
        .any(|k| raw.get(k).is_some_and(Value::is_object));
    if known {
        Ok(raw)
    } else {
        Err(err(
            ErrorCode::NotFound,
            format!("group {group_id} not found"),
        ))
    }
}

async fn detail_info(ctx: &ExtCtx<'_>, group_id: u64) -> ControlReply {
    let raw = match group_detail(ctx, group_id).await {
        Ok(raw) => raw,
        Err(failure) => return failure,
    };
    let Some(detail) = raw.get("detail").and_then(Value::as_object) else {
        return err(
            ErrorCode::HostRejected,
            format!("the host returned no detail for group {group_id}"),
        );
    };
    ControlReply::Ok(ControlData::Json {
        value: detail_view(group_id, detail, &raw),
    })
}

fn detail_view(group_id: u64, detail: &Map<String, Value>, raw: &Value) -> Value {
    let mut out = detail.clone();
    if let Value::Object(info) = normalize_group_info(group_id, raw) {
        out.extend(info);
    }
    if let Some(shut_until) = detail.get("shutUpAllTimestamp").and_then(flag_value) {
        out.insert(
            "group_all_shut".into(),
            json!(if shut_until > 0 { -1 } else { 0 }),
        );
    }
    let remark = raw.pointer("/summary/remarkName").and_then(Value::as_str);
    out.insert("group_remark".into(), json!(remark.unwrap_or_default()));
    Value::Object(out)
}

async fn kick_members(
    ctx: &ExtCtx<'_>,
    group_id: u64,
    user_ids: &[u64],
    refuse: bool,
) -> ControlReply {
    let mut uids = Vec::with_capacity(user_ids.len());
    for &uin in user_ids {
        match resolve_uin_to_uid(ctx.store, ctx.bridge, uin).await {
            Some(uid) => uids.push(uid),
            None => return err(ErrorCode::NotFound, format!("member {uin} uid unresolved")),
        }
    }
    let args = vec![
        json!(group_id.to_string()),
        json!(uids),
        json!(refuse),
        json!(""),
    ];
    svc_ack(ctx.bridge, "group", "kickMember", args).await
}

async fn set_portrait(ctx: &ExtCtx<'_>, group_id: u64, source: &str) -> ControlReply {
    let staged = match stage_single_file(source, ctx.media_cfg).await {
        Ok(staged) => staged,
        Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
    };
    let path = match relay_staged_file(ctx.bridge, &staged).await {
        Ok(path) => path,
        Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
    };
    let args = vec![json!(group_id.to_string()), json!(path)];
    svc_ack(ctx.bridge, "group", "setHeader", args).await
}

async fn share_link(ctx: &ExtCtx<'_>, req: Value) -> ControlReply {
    let raw = match svc_value(ctx.bridge, "group", "getJoinGroupLink", vec![req]).await {
        Ok(raw) => raw,
        Err(failure) => return failure,
    };
    match raw
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        Some(url) => ControlReply::Ok(ControlData::Json {
            value: json!({ "url": url }),
        }),
        None => err(ErrorCode::HostRejected, "the host returned no share link"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext_chat_tools::tests::Fixture;

    #[test]
    fn templates_carry_every_section() {
        for key in ["detail", "ext", "extFilter"] {
            assert!(TEMPLATES[key].is_object(), "{key}");
        }
        assert!(TEMPLATES["detail"]["modifyInfo"].is_object());
    }

    #[test]
    fn invite_policy_keeps_unrelated_privilege_bits() {
        let detail = json!({ "privilegeFlag": 0x0410_0001_i64 });
        let change = ManagementChange::MemberInvite {
            policy: InvitePolicy::NoApprovalUnder100,
        };
        let changes = management_changes(&detail, &change).expect("changes");
        assert_eq!(
            changes[0].modify["appPrivilegeFlag"],
            json!(0x0200_0001_i64)
        );
        assert_eq!(changes[0].modify["allowMemberInvite"], json!(1));
    }

    #[test]
    fn permissions_skip_unchanged_switches_and_stack_the_rest() {
        let detail = json!({ "privilegeFlag": "1" });
        let change = ManagementChange::MemberPermissions {
            upload_album: Some(false),
            temporary_session: Some(false),
            create_group: Some(true),
        };
        let changes = management_changes(&detail, &change).expect("changes");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].setting, "allow_member_temporary_session");
        assert_eq!(changes[0].modify["appPrivilegeFlag"], json!(0x1_0001_i64));
        assert_eq!(changes[0].op, PERMISSION_OP);
    }

    #[test]
    fn unknown_current_flags_refuse_the_change() {
        let change = ManagementChange::NewMemberHistory { visible: true };
        let reason = management_changes(&json!({}), &change).expect_err("refused");
        assert!(reason.contains("groupFlagExt4"), "{reason}");
        let hidden = json!({ "groupFlagExt4": 4 });
        let off = ManagementChange::NewMemberHistory { visible: false };
        let changes = management_changes(&hidden, &off).expect("changes");
        assert_eq!(changes[0].modify["groupFlagExt4"], json!(0));
    }

    #[test]
    fn add_option_only_sends_an_answer_for_answered_questions() {
        let answered = add_option_change(4, "q".into(), "a".into());
        assert_eq!(answered.modify["groupAnswer"], json!("a"));
        let reviewed = add_option_change(5, "q".into(), "a".into());
        assert_eq!(
            (
                &reviewed.filter["groupAnswer"],
                &reviewed.modify["groupAnswer"]
            ),
            (&json!(0), &json!(""))
        );
        let param = detail_param(9, &reviewed);
        assert_eq!(param["groupCode"], json!("9"));
        assert_eq!(param["modifyInfo"]["groupQuestion"], json!("q"));
        assert_eq!(param["modifyInfo"]["groupName"], json!(""));
    }

    fn settings_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getGroupDetail" if args[0] == json!("901") => {
                json!({ "summary": { "groupCode": "901" }, "detail": null })
            }
            "getGroupDetail" => json!({ "detail": { "groupCode": args[0], "privilegeFlag": 0 } }),
            "modifyGroupDetailInfoV2" if args[1] == json!(PERMISSION_OP) => {
                let flag = &args[0]["modifyInfo"]["appPrivilegeMask"];
                if *flag == json!(CREATE_GROUP_FLAG) {
                    json!({ "result": 7, "errMsg": "denied" })
                } else {
                    json!({ "result": 0 })
                }
            }
            "modifyGroupExtInfoV2" => json!({ "result": 0 }),
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn concurrent_management_changes_read_flags_after_each_other() {
        let fx = Fixture::new("grp_gate", settings_host).await;
        let set = |change| GroupSettingAction::SetManagement {
            group_id: 900,
            change,
        };
        let invite = set(ManagementChange::MemberInvite {
            policy: InvitePolicy::Disabled,
        });
        let album = set(ManagementChange::MemberPermissions {
            upload_album: Some(false),
            temporary_session: None,
            create_group: None,
        });
        let ctx = fx.ctx();
        tokio::join!(
            execute_group_setting(&ctx, invite),
            execute_group_setting(&ctx, album)
        );
        let calls = fx.calls();
        let names: Vec<&str> = calls.iter().map(|c| c.0.as_str()).collect();
        let one_change = ["getGroupDetail", "modifyGroupDetailInfoV2"];
        assert_eq!(names, one_change.repeat(2));
        fx.finish();
    }

    #[tokio::test]
    async fn detail_info_needs_the_detail_and_reports_only_known_mute_state() {
        let fx = Fixture::new("grp_detail", settings_host).await;
        let detail_of = |group_id| GroupSettingAction::GetDetailInfo { group_id };
        let missing = execute_group_setting(&fx.ctx(), detail_of(901)).await;
        assert!(
            matches!(
                missing,
                ControlReply::Err {
                    code: ErrorCode::HostRejected,
                    ..
                }
            ),
            "{missing:?}"
        );
        let known = execute_group_setting(&fx.ctx(), detail_of(900)).await;
        let ControlReply::Ok(ControlData::Json { value }) = known else {
            panic!("{known:?}");
        };
        assert_eq!(value["group_id"], json!(900));
        assert!(value.get("group_all_shut").is_none());
        fx.finish();
    }

    #[tokio::test]
    async fn partial_permission_failure_names_what_already_took_effect() {
        let fx = Fixture::new("grp_settings", settings_host).await;
        let action = GroupSettingAction::SetManagement {
            group_id: 900,
            change: ManagementChange::MemberPermissions {
                upload_album: Some(false),
                temporary_session: None,
                create_group: Some(false),
            },
        };
        let reply = execute_group_setting(&fx.ctx(), action).await;
        let ControlReply::Err { message, .. } = reply else {
            panic!("expected failure, got {reply:?}");
        };
        assert!(
            message.contains("already applied: allow_member_upload_album"),
            "{message}"
        );
        let robot = GroupSettingAction::SetRobotAddOption {
            group_id: 900,
            member_switch: None,
            member_examine: Some(2),
        };
        execute_group_setting(&fx.ctx(), robot).await;
        let calls = fx.calls();
        let (_, ext) = calls.last().expect("ext call");
        assert_eq!(ext[0]["extInfo"]["inviteRobotMemberExamine"], json!(2));
        assert_eq!(ext[1]["inviteRobotMemberExamine"], json!(1));
        assert_eq!(ext[1]["inviteRobotMemberSwitch"], json!(0));
        fx.finish();
    }
}
