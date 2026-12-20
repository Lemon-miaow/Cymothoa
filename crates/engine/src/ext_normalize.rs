use serde_json::{Value, json};

/// Normalizes host profile core/detail response to OneBot v11 `get_stranger_info` shape.
pub fn normalize_stranger_info(user_id: u64, uid: &str, raw: &Value) -> Value {
    let core = raw.get("core");
    let detail = raw.get("detail");
    let core_info = core.and_then(|c| c.get("coreInfo"));
    let base_info = core.and_then(|c| c.get("baseInfo"));
    let nickname = first_str(&[
        detail.and_then(|d| d.get("nick")),
        core_info.and_then(|c| c.get("nick")),
        core.and_then(|c| c.get("nick")),
    ]);
    let qid = first_str(&[
        detail.and_then(|d| d.get("qid")),
        core_info.and_then(|c| c.get("qid")),
    ]);
    let sign = first_str(&[
        detail.and_then(|d| d.get("longNick")),
        base_info.and_then(|b| b.get("longNick")),
    ]);
    let sex_code = detail
        .and_then(|d| d.get("sex"))
        .or_else(|| base_info.and_then(|b| b.get("sex")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sex = match sex_code {
        1 => "male",
        2 => "female",
        _ => "unknown",
    };
    let age = detail
        .and_then(|d| d.get("age"))
        .or_else(|| base_info.and_then(|b| b.get("age")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let level = detail
        .and_then(|d| d.get("qqLevel"))
        .and_then(|l| l.get("level"))
        .or_else(|| detail.and_then(|d| d.get("qqLevel")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    json!({
        "user_id": user_id,
        "uid": uid,
        "nickname": nickname,
        "sex": sex,
        "age": age,
        "qid": qid,
        "level": level,
        "sign": sign,
    })
}

/// Normalizes host `getBuddyListV2` categories into the `get_friends_with_category` shape.
pub fn normalize_friends_with_category(raw: &Value) -> Value {
    let cats = raw.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let out: Vec<Value> = cats
        .iter()
        .map(|cat| {
            let buddies = cat
                .get("buddyList")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .filter_map(|b| {
                    let uin = parse_u64(b.get("uin"))?;
                    Some(json!({
                        "user_id": uin,
                        "uid": str_field(b, "uid"),
                        "nickname": str_field(b, "nick"),
                        "remark": str_field(b, "remark"),
                    }))
                })
                .collect::<Vec<_>>();
            json!({
                "categoryId": cat.get("categoryId").and_then(Value::as_u64).unwrap_or(0),
                "categoryName": str_field(cat, "categoryName"),
                "categoryMbCount": buddies.len(),
                "buddyList": buddies,
            })
        })
        .collect();
    Value::Array(out)
}

/// Normalizes host group summary/detail response to OneBot v11 `get_group_info` shape.
pub fn normalize_group_info(group_id: u64, raw: &Value) -> Value {
    let detail = raw.get("detail");
    let summary = raw.get("summary");
    let group_name = first_str(&[
        detail.and_then(|d| d.get("groupName")),
        summary.and_then(|s| s.get("groupName")),
    ]);
    let member_count = first_u64(&[
        detail.and_then(|d| d.get("memberNum")),
        summary.and_then(|s| s.get("memberCount")),
    ]);
    let max_member_count = first_u64(&[
        detail.and_then(|d| d.get("maxMemberNum")),
        summary.and_then(|s| s.get("maxMember")),
    ]);
    let group_memo = first_str(&[
        detail.and_then(|d| d.get("fingerMemo")),
        detail.and_then(|d| d.get("richFingerMemo")),
        detail.and_then(|d| d.get("groupMemo")),
        summary.and_then(|s| s.get("groupMemo")),
    ]);
    let create_time = first_u64(&[
        detail.and_then(|d| d.get("createTime")),
        detail.and_then(|d| d.get("groupCreateTime")),
    ]);
    let group_level = first_u64(&[detail.and_then(|d| d.get("groupGrade"))]);
    json!({
        "group_id": group_id,
        "group_name": group_name,
        "member_count": member_count,
        "max_member_count": max_member_count,
        "group_memo": group_memo,
        "group_create_time": create_time,
        "group_level": group_level,
    })
}

/// Normalizes host `getGroupRemainAtTimes` to OneBot v11 `get_group_at_all_remain`.
pub fn normalize_at_all_remain(raw: &Value) -> Value {
    let info = raw.get("atInfo").unwrap_or(raw);
    let can_at_all = info
        .get("canAtAll")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let group_rem = parse_u64(info.get("RemainAtAllCountForGroup")).unwrap_or(0);
    let uin_rem = parse_u64(info.get("RemainAtAllCountForUin")).unwrap_or(0);
    json!({
        "can_at_all": can_at_all,
        "remain_at_all_count_for_group": group_rem,
        "remain_at_all_count_for_uin": uin_rem,
    })
}

/// Normalizes muted group members list to OneBot `get_group_shut_list`.
pub fn normalize_shut_list(raw: &Value) -> Value {
    let items = raw.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let out: Vec<Value> = items
        .iter()
        .filter_map(|m| {
            let uin = parse_u64(m.get("uin"))?;
            Some(json!({
                "user_id": uin,
                "uid": str_field(m, "uid"),
                "nickname": str_field(m, "nick"),
                "card": str_field(m, "cardName"),
                "shut_up_timestamp": parse_u64(m.get("shutUpTime")).unwrap_or(0),
            }))
        })
        .collect();
    Value::Array(out)
}

/// Normalizes `getSingleScreenNotifies` into OneBot `get_group_system_msg`.
pub fn normalize_system_msg(raw: &Value) -> Value {
    let items = raw
        .get("notifies")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut invited = Vec::new();
    let mut join = Vec::new();
    for item in items {
        let ntype = item.get("type").and_then(Value::as_u64).unwrap_or(0);
        let group_id = item
            .get("group")
            .and_then(|g| parse_u64(g.get("groupCode")))
            .or_else(|| parse_u64(item.get("groupCode")))
            .unwrap_or(0);
        let group_name = item
            .get("group")
            .map(|g| str_field(g, "groupName"))
            .unwrap_or_default();
        let entry = json!({
            "request_id": parse_u64(item.get("seq")).unwrap_or(0),
            "flag": format!("{}|{ntype}|{group_id}", str_field(item, "seq")),
            "group_id": group_id,
            "group_name": group_name,
            "invitor_uid": nested_str(item, "user2", "uid"),
            "requester_uid": nested_str(item, "user1", "uid"),
            "requester_nick": nested_str(item, "user1", "nickName"),
            "message": str_field(item, "postscript"),
            "checked": item.get("status").and_then(Value::as_u64).unwrap_or(1) > 1,
        });
        match ntype {
            1 => invited.push(entry),
            5 | 7 => join.push(entry),
            _ => {}
        }
    }
    json!({ "invited_requests": invited, "join_requests": join })
}

/// Normalizes host `fetchGroupEssenceListV2` into OneBot `get_essence_msg_list`.
pub fn normalize_essence_list(raw: &Value) -> Value {
    let items = raw
        .get("msgList")
        .or_else(|| raw.get("essenceList"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let out: Vec<Value> = items
        .iter()
        .map(|it| {
            json!({
                "sender_id": parse_u64(it.get("senderUin")).unwrap_or(0),
                "sender_nick": str_field(it, "senderNick"),
                "sender_time": parse_u64(it.get("senderTime")).unwrap_or(0),
                "operator_id": parse_u64(it.get("addDigestUin")).unwrap_or(0),
                "operator_nick": str_field(it, "addDigestNick"),
                "operator_time": parse_u64(it.get("addDigestTime")).unwrap_or(0),
                "message_seq": parse_u64(it.get("msgSeq")).unwrap_or(0),
                "message_id": parse_u64(it.get("msgSeq")).unwrap_or(0),
                "content": it.get("msgContent").cloned().unwrap_or_else(|| json!([])),
            })
        })
        .collect();
    Value::Array(out)
}

/// Normalizes `onGetGroupBulletinListResult` into OneBot `_get_group_notice`.
pub fn normalize_group_bulletins(raw: &Value) -> Value {
    let feeds = raw
        .get("result")
        .and_then(|r| r.get("feeds"))
        .or_else(|| raw.get("feeds"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let out: Vec<Value> = feeds
        .iter()
        .map(|f| {
            let msg = f.get("msg");
            json!({
                "notice_id": str_field(f, "feedId"),
                "sender_id": parse_u64(f.get("uin")).unwrap_or(0),
                "publish_time": parse_u64(f.get("publishTime")).unwrap_or(0),
                "message": {
                    "text": msg.map(|m| str_field(m, "text")).unwrap_or_default(),
                    "images": msg.and_then(|m| m.get("pics")).cloned().unwrap_or_else(|| json!([])),
                }
            })
        })
        .collect();
    Value::Array(out)
}

/// Normalizes `getGroupSpace` + `batchGetGroupFileCount` into OneBot `get_group_file_system_info`.
pub fn normalize_fs_info(raw: &Value) -> Value {
    let sp = raw
        .get("space")
        .and_then(|s| s.get("groupSpaceResult"))
        .or_else(|| raw.get("groupSpaceResult"))
        .unwrap_or(raw);
    let file_count = parse_u64(raw.get("fileCount")).unwrap_or(0);
    let total_space = parse_u64(sp.get("totalSpace")).unwrap_or(0);
    let used_space = parse_u64(sp.get("usedSpace")).unwrap_or(0);
    json!({
        "file_count": file_count,
        "limit_count": 1000,
        "used_space": used_space,
        "total_space": total_space,
    })
}

/// Normalizes `onGroupFileInfoUpdate` items into OneBot `{ files, folders }`.
pub fn normalize_group_files(group_id: u64, raw: &Value) -> Value {
    let items = raw
        .get("item")
        .or_else(|| raw.get("items"))
        .or_else(|| raw.get("fileList"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for item in items {
        let typ = item.get("type").and_then(Value::as_u64).unwrap_or(0);
        if let Some(f) = item.get("fileInfo").filter(|v| !v.is_null() && typ != 2) {
            files.push(encode_group_file(group_id, f));
        } else if let Some(d) = item.get("folderInfo").filter(|v| !v.is_null()) {
            folders.push(encode_group_folder(group_id, d));
        }
    }
    json!({ "files": files, "folders": folders })
}

fn encode_group_file(group_id: u64, f: &Value) -> Value {
    json!({
        "group_id": group_id,
        "file_id": str_field(f, "fileId"),
        "file_name": str_field(f, "fileName"),
        "busid": f.get("busId").and_then(Value::as_i64).unwrap_or(102),
        "file_size": parse_u64(f.get("fileSize")).unwrap_or(0),
        "upload_time": file_upload_time(f),
        "dead_time": parse_u64(f.get("deadTime")).unwrap_or(0),
        "modify_time": parse_u64(f.get("modifyTime")).unwrap_or(0),
        "download_times": parse_u64(f.get("downloadTimes")).unwrap_or(0),
        "uploader": parse_u64(f.get("uploaderUin")).unwrap_or(0),
        "uploader_name": str_field(f, "uploaderName"),
    })
}

// The host leaves uploadTime zero and stores the upload timestamp in uploadedSize.
fn file_upload_time(f: &Value) -> u64 {
    parse_u64(f.get("uploadTime"))
        .filter(|t| *t != 0)
        .or_else(|| parse_u64(f.get("uploadedSize")))
        .unwrap_or(0)
}

fn encode_group_folder(group_id: u64, d: &Value) -> Value {
    json!({
        "group_id": group_id,
        "folder_id": str_field(d, "folderId"),
        "folder_name": str_field(d, "folderName"),
        "create_time": parse_u64(d.get("createTime")).unwrap_or(0),
        "creator": parse_u64(d.get("creatorUin")).unwrap_or(0),
        "creator_name": str_field(d, "creatorName"),
        "total_file_count": parse_u64(d.get("totalFileCount")).unwrap_or(0),
    })
}

/// Normalizes `getOnLineDev` into OneBot `get_online_clients`.
pub fn normalize_online_clients(raw: &Value) -> Value {
    let devs = raw
        .get("onLineDev")
        .or_else(|| raw.get("devList"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let clients: Vec<Value> = devs
        .iter()
        .map(|d| {
            let kind = first_str(&[d.get("devType"), d.get("subTitle")]);
            let client_type = parse_u64(d.get("clientType"));
            json!({
                "app_id": parse_u64(d.get("appId")).unwrap_or(0),
                "device_name": first_str(&[d.get("devName"), d.get("instanceName"), d.get("devUid")]),
                "device_kind": match client_type {
                    Some(t) if kind.is_empty() => format!("client type {t}"),
                    _ => kind,
                },
            })
        })
        .collect();
    json!({ "clients": clients })
}

fn str_field(obj: &Value, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn nested_str(obj: &Value, parent: &str, key: &str) -> String {
    obj.get(parent)
        .map(|p| str_field(p, key))
        .unwrap_or_default()
}

fn first_str(vals: &[Option<&Value>]) -> String {
    for v in vals.iter().flatten() {
        if let Some(s) = v.as_str()
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    String::new()
}

fn first_u64(vals: &[Option<&Value>]) -> u64 {
    for v in vals {
        if let Some(n) = parse_u64(*v) {
            return n;
        }
    }
    0
}

fn parse_u64(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed_file(upload_time: u64, uploaded_size: &str) -> Value {
        let raw = json!({ "item": [{ "type": 1, "fileInfo": {
            "fileId": "/a", "fileName": "a.txt", "fileSize": "59",
            "uploadTime": upload_time, "uploadedSize": uploaded_size, "modifyTime": 1_794_459_011_u64,
        }}]});
        normalize_group_files(1, &raw)["files"][0].clone()
    }

    #[test]
    fn system_msg_flags_carry_type_and_group_for_approval() {
        let raw = json!({ "notifies": [
            { "type": 7, "seq": "1700000000123", "status": 1, "group": { "groupCode": "555", "groupName": "g" } },
            { "type": 5, "seq": "9", "status": 2, "group": { "groupCode": "555" } },
            { "type": 1, "seq": "8", "status": 1, "group": { "groupCode": "556" } },
            { "type": 8, "seq": "7", "group": { "groupCode": "555" } },
        ]});
        let out = normalize_system_msg(&raw);
        assert_eq!(out["join_requests"][0]["flag"], "1700000000123|7|555");
        assert_eq!(out["join_requests"][1]["checked"], true);
        assert_eq!(out["join_requests"].as_array().map(Vec::len), Some(2));
        assert_eq!(out["invited_requests"][0]["flag"], "8|1|556");
    }

    #[test]
    fn online_clients_fall_back_to_watch_device_fields() {
        let raw =
            json!({ "onLineDev": [{ "clientType": 65793, "devUid": "d1", "instanceId": 2 }] });
        let out = normalize_online_clients(&raw);
        assert_eq!(out["clients"][0]["device_name"], "d1");
        assert_eq!(out["clients"][0]["device_kind"], "client type 65793");
    }

    #[test]
    fn group_info_reads_watch_detail_field_names() {
        let raw = json!({ "summary": null, "detail": {
            "groupCode": "123", "groupName": "g", "memberNum": 3, "maxMemberNum": 200,
            "groupMemo": "memo", "groupCreateTime": 1_700_000_000, "groupGrade": 2 } });
        let out = normalize_group_info(123, &raw);
        assert_eq!(out["group_memo"], "memo");
        assert_eq!(out["group_create_time"], 1_700_000_000_u64);
        assert_eq!(out["member_count"], 3);
    }

    #[test]
    fn upload_time_reads_the_timestamp_the_host_puts_in_uploaded_size() {
        assert_eq!(
            listed_file(0, "1794459010")["upload_time"],
            1_794_459_010_u64
        );
        assert_eq!(
            listed_file(1_794_459_000, "59")["upload_time"],
            1_794_459_000_u64
        );
    }
}
