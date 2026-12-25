use control::{
    AlbumAction, AlbumTarget, ControlClient, ControlCommand, GroupSettingAction, InvitePolicy,
    ManagementChange,
};
use serde_json::Value;

use super::{
    OneBotResponse, Parsed, missing, optional_param, param_flag, param_str, param_u32, required_id,
    required_param, unwrap_json_reply,
};

const SETTING_ACTIONS: [&str; 10] = [
    "get_group_detail_info",
    "set_group_kick_members",
    "set_group_portrait",
    "set_group_add_option",
    "set_group_search",
    "set_group_robot_add_option",
    "set_group_member_invite_policy",
    "set_group_new_member_history_visibility",
    "set_group_member_permissions",
    "get_group_share_link",
];

const ALBUM_ACTIONS: [&str; 6] = [
    "get_qun_album_list",
    "get_group_album_media_list",
    "set_group_album_media_like",
    "cancel_group_album_media_like",
    "del_group_album_media",
    "do_group_album_comment",
];

const JOIN_BY_ANSWER: u32 = 4;
const JOIN_BY_REVIEWED_ANSWER: u32 = 5;

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    Some(match parse(action, params)? {
        Ok(cmd) => unwrap_json_reply(client.request(cmd).await),
        Err(resp) => resp,
    })
}

fn parse(action: &str, params: &Value) -> Option<Parsed<ControlCommand>> {
    let is_setting = SETTING_ACTIONS.contains(&action);
    if !is_setting && !ALBUM_ACTIONS.contains(&action) {
        return None;
    }
    let group_id = match required_id(params, "group_id") {
        Ok(group_id) => group_id,
        Err(resp) => return Some(Err(resp)),
    };
    Some(if is_setting {
        setting(action, group_id, params).map(ControlCommand::GroupSetting)
    } else {
        album(action, group_id, params).map(ControlCommand::Album)
    })
}

fn setting(action: &str, group_id: u64, params: &Value) -> Parsed<GroupSettingAction> {
    match action {
        "get_group_detail_info" => Ok(GroupSettingAction::GetDetailInfo { group_id }),
        "set_group_kick_members" => Ok(GroupSettingAction::KickMembers {
            group_id,
            user_ids: user_ids(params)?,
            reject_add_request: optional_param(params, "reject_add_request", param_flag)?
                .unwrap_or(false),
        }),
        "set_group_portrait" => Ok(GroupSettingAction::SetPortrait {
            group_id,
            file: required_param(params, "file", param_str)?,
        }),
        "set_group_add_option" => add_option(group_id, params),
        "get_group_share_link" => Ok(GroupSettingAction::GetShareLink {
            group_id,
            short_url: optional_param(params, "need_short_url", param_flag)?.unwrap_or(true),
            src_id: optional_param(params, "src_id", param_u32)?.unwrap_or(73),
            additional_param: optional_param(params, "additional_param", param_str)?
                .unwrap_or_default(),
        }),
        other => switches(other, group_id, params),
    }
}

/// The host overwrites the stored question and answer whenever the join mode uses them.
fn add_option(group_id: u64, params: &Value) -> Parsed<GroupSettingAction> {
    let add_type = required_param(params, "add_type", param_u32)?;
    let question = optional_param(params, "group_question", param_str)?.unwrap_or_default();
    let answer = optional_param(params, "group_answer", param_str)?.unwrap_or_default();
    match add_type {
        JOIN_BY_ANSWER | JOIN_BY_REVIEWED_ANSWER if question.is_empty() => {
            Err(missing("group_question"))
        }
        JOIN_BY_ANSWER if answer.is_empty() => Err(missing("group_answer")),
        _ => Ok(GroupSettingAction::SetAddOption {
            group_id,
            add_type,
            question,
            answer,
        }),
    }
}

fn switches(action: &str, group_id: u64, params: &Value) -> Parsed<GroupSettingAction> {
    match action {
        "set_group_search" => {
            let (no_code_finger_open, no_finger_open) =
                at_least_one(params, ["no_code_finger_open", "no_finger_open"])?;
            Ok(GroupSettingAction::SetSearch {
                group_id,
                no_code_finger_open,
                no_finger_open,
            })
        }
        "set_group_robot_add_option" => {
            let (member_switch, member_examine) =
                at_least_one(params, ["robot_member_switch", "robot_member_examine"])?;
            Ok(GroupSettingAction::SetRobotAddOption {
                group_id,
                member_switch,
                member_examine,
            })
        }
        other => Ok(GroupSettingAction::SetManagement {
            group_id,
            change: management(other, params)?,
        }),
    }
}

fn management(action: &str, params: &Value) -> Parsed<ManagementChange> {
    match action {
        "set_group_member_invite_policy" => Ok(ManagementChange::MemberInvite {
            policy: invite_policy(params)?,
        }),
        "set_group_new_member_history_visibility" => Ok(ManagementChange::NewMemberHistory {
            visible: required_param(params, "visible", param_flag)?,
        }),
        _ => {
            let allowed = |key| optional_param(params, key, param_flag);
            let change = ManagementChange::MemberPermissions {
                upload_album: allowed("allow_member_upload_album")?,
                temporary_session: allowed("allow_member_temporary_session")?,
                create_group: allowed("allow_member_create_group")?,
            };
            match change {
                ManagementChange::MemberPermissions {
                    upload_album: None,
                    temporary_session: None,
                    create_group: None,
                } => Err(missing("at least one allow_member_* permission")),
                change => Ok(change),
            }
        }
    }
}

fn invite_policy(params: &Value) -> Parsed<InvitePolicy> {
    match param_str(params, "policy").as_deref() {
        Some("disabled") => Ok(InvitePolicy::Disabled),
        Some("require_approval") => Ok(InvitePolicy::RequireApproval),
        Some("no_approval") => Ok(InvitePolicy::NoApproval),
        Some("no_approval_under_100") => Ok(InvitePolicy::NoApprovalUnder100),
        _ => Err(OneBotResponse::err(
            1400,
            "policy must be disabled, require_approval, no_approval or no_approval_under_100",
        )),
    }
}

fn album(action: &str, group_id: u64, params: &Value) -> Parsed<AlbumAction> {
    let attach_info = optional_param(params, "attach_info", param_str)?.unwrap_or_default();
    let required = |key| required_param(params, key, param_str);
    match action {
        "get_qun_album_list" => Ok(AlbumAction::List {
            group_id,
            attach_info,
        }),
        "get_group_album_media_list" => Ok(AlbumAction::MediaList {
            group_id,
            album_id: required("album_id")?,
            attach_info,
        }),
        "set_group_album_media_like" | "cancel_group_album_media_like" => Ok(AlbumAction::Like {
            group_id,
            album_id: required("album_id")?,
            batch_id: required("batch_id")?,
            lloc: optional_param(params, "lloc", param_str)?,
            like: action == "set_group_album_media_like",
        }),
        "del_group_album_media" => Ok(AlbumAction::DeleteMedia {
            group_id,
            album_id: required("album_id")?,
            lloc: required("lloc")?,
        }),
        _ => Ok(AlbumAction::Comment {
            group_id,
            album_id: required("album_id")?,
            target: album_target(params)?,
            content: required("content")?,
        }),
    }
}

fn album_target(params: &Value) -> Parsed<AlbumTarget> {
    let lloc = optional_param(params, "lloc", param_str)?;
    let batch_id = optional_param(params, "batch_id", param_str)?;
    match (lloc, batch_id) {
        (Some(lloc), batch_id) => Ok(AlbumTarget::Media {
            lloc,
            batch_id: batch_id.unwrap_or_default(),
        }),
        (None, Some(batch_id)) => Ok(AlbumTarget::Batch { batch_id }),
        (None, None) => Err(missing("lloc or batch_id")),
    }
}

fn user_ids(params: &Value) -> Parsed<Vec<u64>> {
    let ids: Option<Vec<u64>> = params
        .get("user_id")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().map(user_id).collect());
    match ids {
        Some(ids) if !ids.is_empty() => Ok(ids),
        _ => Err(OneBotResponse::err(
            1400,
            "user_id must be a non-empty array of QQ numbers",
        )),
    }
}

fn user_id(value: &Value) -> Option<u64> {
    let id = value.as_u64().or_else(|| value.as_str()?.parse().ok())?;
    (id > 0).then_some(id)
}

fn at_least_one(params: &Value, keys: [&str; 2]) -> Parsed<(Option<u32>, Option<u32>)> {
    let first = optional_param(params, keys[0], param_u32)?;
    let second = optional_param(params, keys[1], param_u32)?;
    match (first, second) {
        (None, None) => Err(missing(&keys.join(" or "))),
        pair => Ok(pair),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parsed(action: &str, params: &Value) -> Parsed<ControlCommand> {
        parse(action, params).expect("routed")
    }

    fn retcode(result: Parsed<ControlCommand>) -> i32 {
        result.err().map_or(0, |resp| resp.retcode)
    }

    #[test]
    fn settings_parse_into_the_host_shapes() {
        assert_eq!(
            parsed(
                "set_group_kick_members",
                &json!({ "group_id": "9", "user_id": ["1", 2] })
            )
            .ok(),
            Some(ControlCommand::GroupSetting(
                GroupSettingAction::KickMembers {
                    group_id: 9,
                    user_ids: vec![1, 2],
                    reject_add_request: false,
                }
            ))
        );
        assert_eq!(
            parsed(
                "set_group_member_permissions",
                &json!({ "group_id": 9, "allow_member_create_group": "false" })
            )
            .ok(),
            Some(ControlCommand::GroupSetting(
                GroupSettingAction::SetManagement {
                    group_id: 9,
                    change: ManagementChange::MemberPermissions {
                        upload_album: None,
                        temporary_session: None,
                        create_group: Some(false),
                    },
                }
            ))
        );
    }

    #[test]
    fn malformed_settings_are_rejected_before_reaching_the_host() {
        let cases = [
            (
                "set_group_kick_members",
                json!({ "group_id": 9, "user_id": [] }),
            ),
            ("set_group_search", json!({ "group_id": 9 })),
            ("set_group_member_permissions", json!({ "group_id": 9 })),
            (
                "set_group_member_invite_policy",
                json!({ "group_id": 9, "policy": "open" }),
            ),
            (
                "set_group_new_member_history_visibility",
                json!({ "group_id": 9 }),
            ),
            (
                "do_group_album_comment",
                json!({ "group_id": 9, "album_id": "a", "content": "c" }),
            ),
            ("get_qun_album_list", json!({})),
            (
                "set_group_kick_members",
                json!({ "group_id": 9, "user_id": [1, 0] }),
            ),
            (
                "set_group_new_member_history_visibility",
                json!({ "group_id": 9, "visible": "yes" }),
            ),
            (
                "set_group_robot_add_option",
                json!({ "group_id": 9, "robot_member_switch": 1, "robot_member_examine": true }),
            ),
            (
                "set_group_add_option",
                json!({ "group_id": 9, "add_type": 4, "group_question": "1+1" }),
            ),
            (
                "set_group_add_option",
                json!({ "group_id": 9, "add_type": 5 }),
            ),
        ];
        for (action, params) in cases {
            assert_eq!(retcode(parsed(action, &params)), 1400, "{action} {params}");
        }
    }

    #[test]
    fn numeric_join_answers_and_capitalized_flags_keep_their_meaning() {
        let option = json!({
            "group_id": 9, "add_type": 4, "group_question": "1+1", "group_answer": 2
        });
        assert_eq!(
            parsed("set_group_add_option", &option).ok(),
            Some(ControlCommand::GroupSetting(
                GroupSettingAction::SetAddOption {
                    group_id: 9,
                    add_type: 4,
                    question: "1+1".into(),
                    answer: "2".into(),
                }
            ))
        );
        let history = json!({ "group_id": 9, "visible": "True" });
        assert_eq!(
            parsed("set_group_new_member_history_visibility", &history).ok(),
            Some(ControlCommand::GroupSetting(
                GroupSettingAction::SetManagement {
                    group_id: 9,
                    change: ManagementChange::NewMemberHistory { visible: true },
                }
            ))
        );
    }

    #[test]
    fn album_comments_pick_a_photo_or_a_batch() {
        let photo = json!({ "group_id": 9, "album_id": "a", "lloc": "p", "content": "c" });
        let batch = json!({ "group_id": 9, "album_id": "a", "batch_id": "b", "content": "c" });
        let target = |params: &Value| match parsed("do_group_album_comment", params) {
            Ok(ControlCommand::Album(AlbumAction::Comment { target, .. })) => Some(target),
            _ => None,
        };
        assert_eq!(
            target(&photo),
            Some(AlbumTarget::Media {
                lloc: "p".into(),
                batch_id: String::new()
            })
        );
        assert_eq!(
            target(&batch),
            Some(AlbumTarget::Batch {
                batch_id: "b".into()
            })
        );
    }
}
