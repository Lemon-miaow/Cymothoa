use std::collections::HashMap;

use control::GroupMemberInfo;
use serde_json::{Value, json};

struct ProfileParts<'a> {
    flat: Option<&'a Value>,
    ext: Option<&'a Value>,
    core: Option<&'a Value>,
    core_info: Option<&'a Value>,
    base_info: Option<&'a Value>,
}

impl<'a> ProfileParts<'a> {
    /// Desktop's newer detail nests simpleInfo/commonExt, while watch and older desktop details are flat.
    fn new(raw: &'a Value) -> Self {
        let flat = raw.get("detail").filter(|v| v.is_object());
        let core = raw
            .get("core")
            .filter(|v| v.is_object())
            .or_else(|| at(flat, "simpleInfo"));
        Self {
            flat,
            ext: at(flat, "commonExt"),
            core,
            core_info: at(core, "coreInfo"),
            base_info: at(core, "baseInfo"),
        }
    }
}

/// Normalizes host profile core/detail response to OneBot v11 `get_stranger_info` shape.
pub fn normalize_stranger_info(user_id: u64, uid: &str, raw: &Value, now_year: u64) -> Value {
    let p = ProfileParts::new(raw);
    let uid = match uid {
        "" => str_field(raw, "uid"),
        known => known.to_string(),
    };
    let sign = first_str(&[at(p.flat, "longNick"), at(p.base_info, "longNick")]);
    json!({
        "user_id": user_id,
        "uid": uid,
        "nickname": first_str(&[at(p.flat, "nick"), at(p.core_info, "nick"), at(p.core, "nick")]),
        "remark": first_str(&[at(p.core_info, "remark"), at(p.flat, "remark")]),
        "sex": sex_name(first_nonzero(&[at(p.flat, "sex"), at(p.base_info, "sex")])),
        "age": profile_age(&p, now_year),
        "qid": first_str(&[at(p.flat, "qid"), at(p.base_info, "qid"), at(p.core_info, "qid")]),
        "level": qq_level(at(p.flat, "qqLevel").or_else(|| at(p.ext, "qqLevel"))),
        "sign": sign,
        "long_nick": sign,
        "area": profile_area(&p),
        "reg_time": first_u64(&[at(p.flat, "regTime"), at(p.ext, "regTime")]),
        "login_days": 0,
    })
}

fn at<'a>(parent: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    parent.and_then(|v| v.get(key))
}

fn sex_name(code: u64) -> &'static str {
    match code {
        1 => "male",
        2 => "female",
        _ => "unknown",
    }
}

fn qq_level(level: Option<&Value>) -> u64 {
    let Some(level) = level else {
        return 0;
    };
    [
        ("crownNum", 64),
        ("sunNum", 16),
        ("moonNum", 4),
        ("starNum", 1),
    ]
    .iter()
    .map(|(key, weight)| first_u64(&[level.get(*key)]).saturating_mul(*weight))
    .fold(0, u64::saturating_add)
}

fn profile_age(p: &ProfileParts<'_>, now_year: u64) -> u64 {
    let age = first_nonzero(&[at(p.flat, "age"), at(p.base_info, "age")]);
    if age != 0 {
        return age;
    }
    let born = first_nonzero(&[
        at(p.flat, "birthdayYear"),
        at(p.flat, "birthday_year"),
        at(p.base_info, "birthdayYear"),
        at(p.base_info, "birthday_year"),
    ]);
    if born == 0 {
        0
    } else {
        now_year.saturating_sub(born)
    }
}

fn profile_area(p: &ProfileParts<'_>) -> String {
    let parts: Vec<String> = ["country", "province", "city"]
        .iter()
        .map(|key| first_str(&[at(p.flat, key), at(p.ext, key)]))
        .filter(|part| !part.is_empty())
        .collect();
    parts.join(" ")
}

/// Returns the UTC calendar year containing `unix_secs`.
pub fn civil_year(unix_secs: u64) -> u64 {
    let days = unix_secs / 86_400 + 719_468;
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    era * 400 + yoe + u64::from((5 * doy + 2) / 153 >= 10)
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

/// Parses host `getAllMemberList` infos into member records, skipping entries without a uin.
pub fn parse_group_members(val: &Value, group_id: u64) -> Vec<GroupMemberInfo> {
    let infos = val
        .get("result")
        .and_then(|r| r.get("infos"))
        .unwrap_or(val);
    let Some(map) = infos.as_object() else {
        return Vec::new();
    };
    map.values()
        .filter_map(|m| member_from_host(m, group_id))
        .collect()
}

fn member_from_host(m: &Value, group_id: u64) -> Option<GroupMemberInfo> {
    let uin = parse_u64(m.get("uin")).filter(|&u| u > 0)?;
    Some(GroupMemberInfo {
        group_id,
        uin,
        uid: str_field(m, "uid"),
        nickname: str_field(m, "nick"),
        card: str_field(m, "cardName"),
        role: member_role(m).into(),
        join_time: first_u64(&[m.get("joinTime")]),
        last_sent_time: first_u64(&[m.get("lastSpeakTime")]),
        level: member_level(m),
        title: str_field(m, "memberSpecialTitle"),
        title_expire_time: first_u64(&[m.get("specialTitleExpireTime")]),
        shut_up_timestamp: first_u64(&[m.get("shutUpTime")]),
        is_robot: m.get("isRobot").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn member_role(m: &Value) -> &'static str {
    match m.get("role").and_then(Value::as_u64) {
        Some(4) => "owner",
        Some(3) => "admin",
        _ => "member",
    }
}

fn member_level(m: &Value) -> u32 {
    let level = first_nonzero(&[m.get("memberRealLevel"), m.get("memberLevel")]);
    u32::try_from(level).unwrap_or(0)
}

/// Normalizes `getSingleScreenNotifies` into OneBot `get_group_system_msg`.
pub fn normalize_system_msg(raw: &Value) -> Value {
    let items = raw
        .get("notifies")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let suffix = if raw.get("doubt").and_then(Value::as_bool) == Some(true) {
        "|1"
    } else {
        ""
    };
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
            "flag": format!("{}|{ntype}|{group_id}{suffix}", str_field(item, "seq")),
            "group_id": group_id,
            "group_name": group_name,
            "invitor_uid": nested_str(item, "user2", "uid"),
            "invitor_nick": nested_str(item, "user2", "nickName"),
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

const SYSTEM_MSG_LISTS: [&str; 2] = ["invited_requests", "join_requests"];
const SYSTEM_MSG_UIDS: [(&str, &str); 2] = [
    ("requester_uid", "requester_uin"),
    ("invitor_uid", "invitor_uin"),
];

/// Every non-empty requester and inviter uid named by normalized system messages.
pub fn system_msg_uids(msgs: &Value) -> Vec<String> {
    SYSTEM_MSG_LISTS
        .iter()
        .filter_map(|list| msgs.get(list).and_then(Value::as_array))
        .flatten()
        .flat_map(|entry| SYSTEM_MSG_UIDS.map(|(uid_key, _)| str_field(entry, uid_key)))
        .filter(|uid| !uid.is_empty())
        .collect()
}

/// Adds `requester_uin` / `invitor_uin` only where the uid resolved to a real number.
pub fn attach_system_msg_uins(msgs: &mut Value, uins: &HashMap<String, u64>) {
    for list in SYSTEM_MSG_LISTS {
        let Some(entries) = msgs.get_mut(list).and_then(Value::as_array_mut) else {
            continue;
        };
        entries
            .iter_mut()
            .for_each(|entry| attach_entry_uins(entry, uins));
    }
}

fn attach_entry_uins(entry: &mut Value, uins: &HashMap<String, u64>) {
    for (uid_key, uin_key) in SYSTEM_MSG_UIDS {
        let uin = uins.get(&str_field(entry, uid_key)).copied();
        if let (Some(uin), Some(obj)) = (uin, entry.as_object_mut()) {
            obj.insert(uin_key.into(), json!(uin));
        }
    }
}

/// Finds the essence `msgList` at the top level or one wrapper down, with its end-of-list flag.
pub fn essence_page(raw: &Value) -> (&[Value], bool) {
    let page = std::iter::once(raw)
        .chain(raw.as_object().into_iter().flat_map(|m| m.values()))
        .find(|node| node.get("msgList").is_some())
        .unwrap_or(raw);
    let items = page
        .get("msgList")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let is_end = page.get("isEnd").and_then(Value::as_bool).unwrap_or(true);
    (items, is_end)
}

/// Normalizes one host essence entry into a NapCat / go-cqhttp `get_essence_msg_list` item.
pub fn normalize_essence_item(it: &Value, message_id: i32) -> Value {
    let (seq, random) = essence_key(it);
    let content: Vec<Value> = it
        .get("msgContent")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(essence_segment)
        .collect();
    json!({
        "msg_seq": seq.unwrap_or(0),
        "msg_random": random.unwrap_or(0),
        "sender_id": parse_u64(it.get("senderUin")).unwrap_or(0),
        "sender_nick": str_field(it, "senderNick"),
        "sender_time": parse_u64(it.get("senderTime")).unwrap_or(0),
        "operator_id": parse_u64(it.get("addDigestUin")).unwrap_or(0),
        "operator_nick": str_field(it, "addDigestNick"),
        "operator_time": parse_u64(it.get("addDigestTime")).unwrap_or(0),
        "message_id": message_id,
        "content": content,
    })
}

fn essence_segment(c: &Value) -> Option<Value> {
    match parse_u64(c.get("msgType"))? {
        1 => Some(json!({ "type": "text", "data": { "text": str_field(c, "text") } })),
        2 => {
            let id = parse_u64(c.get("faceIndex"))?;
            Some(json!({ "type": "face", "data": { "id": id.to_string() } }))
        }
        3 => {
            let url = str_field(c, "imageUrl");
            Some(json!({ "type": "image", "data": { "file": url, "url": url } }))
        }
        _ => None,
    }
}

/// Returns the `(msgSeq, msgRandom)` pair identifying a message record or an essence entry.
pub fn essence_key(it: &Value) -> (Option<u64>, Option<u64>) {
    (parse_u64(it.get("msgSeq")), msg_random(it.get("msgRandom")))
}

/// Reads a message random as the unsigned 32-bit value, whether the host sent it signed or not.
pub fn msg_random(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    let n = v
        .as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))?;
    u64::try_from(n & 0xffff_ffff).ok()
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
        "used_space": used_space,
        "total_space": total_space,
    })
}

/// Returns the entries of one `getGroupFileList` page.
pub fn group_file_items(raw: &Value) -> &[Value] {
    raw.get("item")
        .or_else(|| raw.get("items"))
        .or_else(|| raw.get("fileList"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Returns the next page's start index, or `None` once the host reports the end or stops advancing.
pub fn next_file_page(raw: &Value, start: u64) -> Option<u64> {
    if raw.get("isEnd").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    parse_u64(raw.get("nextIndex")).filter(|&next| next > start)
}

/// Normalizes `onGroupFileInfoUpdate` items into OneBot `{ files, folders }`.
pub fn normalize_group_files(group_id: u64, raw: &Value) -> Value {
    let items = group_file_items(raw);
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

fn first_nonzero(vals: &[Option<&Value>]) -> u64 {
    vals.iter()
        .filter_map(|v| parse_u64(*v))
        .find(|&n| n > 0)
        .unwrap_or(0)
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
    fn file_pages_advance_only_while_the_host_says_more_remain() {
        let next = |raw: Value, start| next_file_page(&raw, start);
        assert_eq!(
            next(json!({ "isEnd": false, "nextIndex": 50 }), 0),
            Some(50)
        );
        assert_eq!(next(json!({ "isEnd": true, "nextIndex": 100 }), 50), None);
        assert_eq!(next(json!({ "nextIndex": 50 }), 0), None);
        assert_eq!(next(json!({ "isEnd": false, "nextIndex": 0 }), 50), None);
        assert_eq!(
            next(json!({ "isEnd": false, "nextIndex": "100" }), 50),
            Some(100)
        );
    }

    #[test]
    fn fs_info_omits_the_limit_count_no_host_reports() {
        let raw = json!({
            "space": { "groupSpaceResult": { "totalSpace": "100", "usedSpace": 40 } },
            "fileCount": 7
        });
        assert_eq!(
            normalize_fs_info(&raw),
            json!({ "file_count": 7, "used_space": 40, "total_space": 100 })
        );
    }

    #[test]
    fn system_msg_flags_carry_type_and_group_for_approval() {
        let raw = json!({ "notifies": [
            { "type": 7, "seq": "1700000000123", "status": 1, "group": { "groupCode": "555", "groupName": "g" } },
            { "type": 5, "seq": "9", "status": 2, "group": { "groupCode": "555" } },
            { "type": 1, "seq": "8", "status": 1, "group": { "groupCode": "556" },
              "user2": { "uid": "u_inv", "nickName": "邀请人" } },
            { "type": 8, "seq": "7", "group": { "groupCode": "555" } },
        ]});
        let out = normalize_system_msg(&raw);
        assert_eq!(out["invited_requests"][0]["invitor_nick"], "邀请人");
        assert_eq!(out["join_requests"][0]["flag"], "1700000000123|7|555");
        assert_eq!(out["join_requests"][1]["checked"], true);
        assert_eq!(out["join_requests"].as_array().map(Vec::len), Some(2));
        assert_eq!(out["invited_requests"][0]["flag"], "8|1|556");
        let doubtful = json!({ "doubt": true, "notifies": [
            { "type": 7, "seq": "1", "status": 1, "group": { "groupCode": "555" } },
        ]});
        assert_eq!(
            normalize_system_msg(&doubtful)["join_requests"][0]["flag"],
            "1|7|555|1"
        );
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
    fn group_members_carry_go_cqhttp_fields_from_both_hosts() {
        let raw = json!({ "errCode": 0, "errMsg": "", "result": { "finish": true, "infos": {
            "u_w": { "uid": "u_w", "uin": "10001", "nick": "w", "cardName": "c", "role": 4,
                "joinTime": 1_600_000_000, "lastSpeakTime": 1_700_000_000, "memberLevel": 3,
                "memberRealLevel": 45, "shutUpTime": 1_800_000_000,
                "specialTitleExpireTime": "1900000000", "memberSpecialTitle": "t", "isRobot": false },
            "u_d": { "uid": "u_d", "uin": 10002, "nick": "d", "role": 2, "joinTime": "1600000001",
                "memberLevel": 7, "memberRealLevel": 0 },
            "u_bad": { "uid": "u_bad", "uin": "0" },
        }}});
        let mut members = parse_group_members(&raw, 7);
        members.sort_by_key(|m| m.uin);
        assert_eq!(members.len(), 2);
        let (w, d) = (&members[0], &members[1]);
        assert_eq!(
            (w.group_id, w.uin, w.role.as_str(), w.level),
            (7, 10001, "owner", 45)
        );
        assert_eq!(
            (w.join_time, w.last_sent_time),
            (1_600_000_000, 1_700_000_000)
        );
        assert_eq!(
            (w.title.as_str(), w.title_expire_time),
            ("t", 1_900_000_000)
        );
        assert_eq!((w.shut_up_timestamp, w.card.as_str()), (1_800_000_000, "c"));
        assert_eq!(
            (d.role.as_str(), d.level, d.join_time),
            ("member", 7, 1_600_000_001)
        );
        assert_eq!(d.title_expire_time, 0);
    }

    #[test]
    fn stranger_info_reads_watch_flat_detail() {
        let raw = json!({ "uin": "10001", "uid": "u_x",
            "core": { "coreInfo": { "nick": "core", "remark": "r" },
                "baseInfo": { "age": 0, "sex": 0, "qid": "q", "longNick": "" } },
            "detail": { "uid": "u_x", "nick": "detail", "sex": 2, "longNick": "sig",
                "qqLevel": { "crownNum": 1, "sunNum": 2, "moonNum": 3, "starNum": 1 },
                "birthdayYear": 2000, "country": "中国", "province": "广东", "city": "深圳",
                "regTime": 1_300_000_000 } });
        let out = normalize_stranger_info(10001, "u_x", &raw, 2026);
        assert_eq!(
            (out["nickname"].as_str(), out["sex"].as_str()),
            (Some("detail"), Some("female"))
        );
        assert_eq!(
            (out["level"].as_u64(), out["age"].as_u64()),
            (Some(109), Some(26))
        );
        assert_eq!(
            (out["qid"].as_str(), out["sign"].as_str()),
            (Some("q"), Some("sig"))
        );
        assert_eq!(out["area"], "中国 广东 深圳");
        assert_eq!(
            (out["reg_time"].as_u64(), out["remark"].as_str()),
            (Some(1_300_000_000), Some("r"))
        );
    }

    #[test]
    fn stranger_info_reads_desktop_nested_detail() {
        let raw = json!({ "uin": "10002", "uid": "u_y", "core": null, "detail": { "uid": "u_y",
            "simpleInfo": { "coreInfo": { "nick": "n" }, "baseInfo": { "age": 30, "sex": 1, "longNick": "s" } },
            "commonExt": { "qqLevel": { "crownNum": 0, "sunNum": 1, "moonNum": 0, "starNum": 2 },
                "regTime": 1_200_000_000 } } });
        let out = normalize_stranger_info(10002, "u_y", &raw, 2026);
        assert_eq!(
            (out["nickname"].as_str(), out["sex"].as_str()),
            (Some("n"), Some("male"))
        );
        assert_eq!(
            (out["age"].as_u64(), out["level"].as_u64()),
            (Some(30), Some(18))
        );
        assert_eq!(
            (out["sign"].as_str(), out["area"].as_str()),
            (Some("s"), Some(""))
        );
        assert_eq!(out["reg_time"], 1_200_000_000_u64);
    }

    #[test]
    fn stranger_uid_falls_back_to_host_reply() {
        let raw = json!({ "uid": "u_z", "detail": {} });
        assert_eq!(normalize_stranger_info(10003, "", &raw, 2026)["uid"], "u_z");
    }

    #[test]
    fn normalizes_essence_item_to_napcat_fields() {
        let raw = json!({ "msgSeq": 1234, "msgRandom": -1_294_967_295_i64,
            "senderUin": "10001", "senderNick": "A", "senderTime": 1_700_000_000,
            "addDigestUin": "20002", "addDigestNick": "B", "addDigestTime": 1_700_000_100,
            "msgContent": [
                { "msgType": 1, "text": "hi" },
                { "msgType": 2, "faceIndex": 14 },
                { "msgType": 3, "imageUrl": "https://x/y.jpg" },
                { "msgType": 4, "fileName": "a" },
            ] });
        let out = normalize_essence_item(&raw, 9);
        assert_eq!(
            (out["msg_seq"].as_u64(), out["msg_random"].as_u64()),
            (Some(1234), Some(3_000_000_001))
        );
        assert_eq!(
            (out["sender_id"].as_u64(), out["operator_id"].as_u64()),
            (Some(10001), Some(20002))
        );
        assert_eq!(
            (out["operator_time"].as_u64(), out["message_id"].as_i64()),
            (Some(1_700_000_100), Some(9))
        );
        assert_eq!(
            out["content"],
            json!([
                { "type": "text", "data": { "text": "hi" } },
                { "type": "face", "data": { "id": "14" } },
                { "type": "image", "data": { "file": "https://x/y.jpg", "url": "https://x/y.jpg" } },
            ])
        );
    }

    #[test]
    fn finds_essence_msg_list_in_any_wrapper() {
        let item = json!({ "msgSeq": 1 });
        let flat = json!({ "msgList": [item], "isEnd": false });
        let wrapped = json!({ "result": 0, "errMsg": "", "essenceList": { "msgList": [item], "isEnd": true } });
        let nested = json!({ "result": { "msgList": [item] } });
        assert_eq!(essence_page(&flat), (&[item.clone()][..], false));
        assert_eq!(essence_page(&wrapped), (&[item.clone()][..], true));
        assert_eq!(essence_page(&nested), (&[item][..], true));
        assert_eq!(essence_page(&json!({ "result": 0 })).0.len(), 0);
    }

    #[test]
    fn civil_year_handles_boundaries() {
        assert_eq!(civil_year(0), 1970);
        assert_eq!(civil_year(951_782_400), 2000);
        assert_eq!(civil_year(1_767_225_599), 2025);
        assert_eq!(civil_year(1_767_225_600), 2026);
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
