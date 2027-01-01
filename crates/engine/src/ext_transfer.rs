use std::fs;
use std::path::{Path, PathBuf};

use control::{
    ControlData, ControlReply, ConversationId, ErrorCode, FlashFilePick, MediaConfig,
    TransferAction,
};
use serde_json::{Value, json};

use crate::error::EngineError;
use crate::ext_commands::{ExtCtx, err, svc_value};
use crate::identity::resolve_uin_to_uid;
use crate::media::{
    StageBudget, StageDir, plain_file_name, relay_file, sniff_file_image_header, stage_file_within,
};
use crate::media_folder::{copy_upload_folder, is_upload_folder};
use crate::stored_media::MediaCtx;
use crate::transcode::extract_first_frame;

const FLASH_SCENE: u32 = 1;
const UPLOAD_SCENE_FILE_SELECTOR: u32 = 10;
const FLASH_LIST_PAGE: u32 = 18;
const MAX_FLASH_PAGES: usize = 100;
const DOWNLOAD_WHOLE_SET: u32 = 1;
const DEST_FRIEND: u32 = 1;
const DEST_GROUP: u32 = 2;
const DEST_STRANGER: u32 = 100;
const C2C: u32 = 1;
const ONLINE_DOWNLOAD: u32 = 1;

pub(crate) async fn execute_transfer(ctx: &ExtCtx<'_>, action: TransferAction) -> ControlReply {
    let reply = match action {
        TransferAction::FlashFilesetInfo { fileset_id } => {
            flash(ctx, "getFileSet", vec![json!({ "fileSetId": fileset_id })]).await
        }
        TransferAction::FlashShareLink { fileset_id } => {
            flash(ctx, "getShareLinkReq", vec![json!(fileset_id)]).await
        }
        TransferAction::FlashFilesetId { share_code } => flash_fileset_id(ctx, &share_code).await,
        TransferAction::DownloadFlash { fileset_id } => {
            let options = json!({ "isIncludeCompressInnerFiles": false });
            let args = vec![json!(fileset_id), json!(DOWNLOAD_WHOLE_SET), options];
            flash(ctx, "startFileSetDownload", args).await
        }
        TransferAction::FlashFileList { fileset_id } => {
            flash_file_page(ctx, &fileset_id, &json!({})).await
        }
        TransferAction::FlashFileUrl { fileset_id, pick } => {
            flash_file_url(ctx, &fileset_id, &pick).await
        }
        TransferAction::SendFlash { fileset_id, target } => {
            send_flash(ctx, fileset_id, target).await
        }
        other => execute_upload(ctx, other).await,
    };
    match reply {
        Ok(value) => ControlReply::Ok(ControlData::Json { value }),
        Err(failure) => failure,
    }
}

async fn execute_upload(ctx: &ExtCtx<'_>, action: TransferAction) -> Result<Value, ControlReply> {
    match action {
        TransferAction::CreateFlashTask {
            files,
            name,
            thumb,
            validity_secs,
        } => create_flash_task(ctx, &files, &name, thumb.as_deref(), validity_secs).await,
        TransferAction::SendOnlineFile {
            user_id,
            file,
            name,
        } => send_online_file(ctx, user_id, &file, &name).await,
        TransferAction::SendOnlineFolder {
            user_id,
            folder,
            name,
        } => send_online_folder(ctx, user_id, &folder, &name).await,
        other => execute_online_file(ctx, other).await,
    }
}

async fn execute_online_file(
    ctx: &ExtCtx<'_>,
    action: TransferAction,
) -> Result<Value, ControlReply> {
    match action {
        TransferAction::OnlineFiles { user_id } => {
            let peer = c2c_peer(ctx, user_id).await?;
            svc_value(ctx.bridge, "msg", "getOnlineFileMsgs", vec![peer]).await
        }
        TransferAction::CancelOnlineFile { user_id, msg_id } => {
            let peer = c2c_peer(ctx, user_id).await?;
            svc_value(
                ctx.bridge,
                "msg",
                "cancelSendMsg",
                vec![peer, json!(msg_id)],
            )
            .await
        }
        TransferAction::AnswerOnlineFile {
            user_id,
            msg_id,
            element_id,
            accept,
        } => {
            let peer_uid = user_uid(ctx, user_id).await?;
            let req = json!({
                "msgId": msg_id, "peerUid": peer_uid, "chatType": C2C, "elementId": element_id,
                "downloadType": ONLINE_DOWNLOAD, "downSourceType": ONLINE_DOWNLOAD,
            });
            let method = if accept {
                "getRichMediaElement"
            } else {
                "refuseGetRichMediaElement"
            };
            svc_value(ctx.bridge, "msg", method, vec![req]).await
        }
        _ => Err(err(ErrorCode::InvalidArgument, "not a transfer action")),
    }
}

async fn flash(ctx: &ExtCtx<'_>, method: &str, args: Vec<Value>) -> Result<Value, ControlReply> {
    svc_value(ctx.bridge, "flash", method, args).await
}

/// Accepts a bare share code or the share link that ends with it.
async fn flash_fileset_id(ctx: &ExtCtx<'_>, share: &str) -> Result<Value, ControlReply> {
    let code = share.split_once('=').map_or(share, |(_, code)| code);
    let raw = flash(ctx, "getFileSetIdByCode", vec![json!(code)]).await?;
    match raw.get("fileSetId").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => Ok(json!({ "fileset_id": id })),
        _ => Err(err(
            ErrorCode::HostRejected,
            "the host knows no file set for this share code",
        )),
    }
}

async fn flash_file_page(
    ctx: &ExtCtx<'_>,
    fileset_id: &str,
    cursor: &Value,
) -> Result<Value, ControlReply> {
    let req = json!({
        "seq": 0, "fileSetId": fileset_id, "isUseCache": false, "sceneType": FLASH_SCENE,
        "reqInfos": [{
            "count": FLASH_LIST_PAGE, "paginationInfo": cursor, "parentId": "", "reqIndexPath": "",
            "reqDepth": 1, "filterCondition": { "fileCategory": 0, "filterType": 0 },
            "sortConditions": [{ "sortField": 0, "sortOrder": 0 }],
            "isNeedPhysicalInfoReady": false,
        }],
    });
    let raw = flash(ctx, "getFileList", vec![req]).await?;
    file_list_response(raw).map_err(|reason| err(ErrorCode::HostRejected, reason))
}

/// The file list reply carries its status inside `rsp` instead of at the top level.
fn file_list_response(raw: Value) -> Result<Value, String> {
    let rsp = raw.get("rsp").cloned().unwrap_or(Value::Null);
    match rsp.get("result").and_then(Value::as_i64) {
        Some(0) => Ok(rsp),
        Some(code) => {
            let message = rsp["errMs"].as_str().unwrap_or_default();
            Err(format!("getFileList failed: {code} {message}"))
        }
        None => Err("getFileList returned no result".into()),
    }
}

async fn flash_file_url(
    ctx: &ExtCtx<'_>,
    fileset_id: &str,
    pick: &FlashFilePick,
) -> Result<Value, ControlReply> {
    let file = find_flash_file(ctx, fileset_id, pick).await?;
    let raw = flash(ctx, "startFileTransferUrl", vec![file]).await?;
    match raw.get("url").and_then(Value::as_str) {
        Some(url) if !url.is_empty() => Ok(json!({ "transferUrl": url })),
        _ => Err(err(
            ErrorCode::HostRejected,
            "the host returned no transfer link",
        )),
    }
}

async fn find_flash_file(
    ctx: &ExtCtx<'_>,
    fileset_id: &str,
    pick: &FlashFilePick,
) -> Result<Value, ControlReply> {
    let (mut cursor, mut seen) = (json!({}), 0);
    for _ in 0..MAX_FLASH_PAGES {
        let page = flash_file_page(ctx, fileset_id, &cursor).await?;
        let lists = page["fileLists"].as_array().ok_or_else(|| {
            err(
                ErrorCode::HostRejected,
                "getFileList returned no file lists",
            )
        })?;
        if let Some(file) = pick_flash_file(lists, pick, seen) {
            return Ok(file.clone());
        }
        cursor = next_flash_cursor(lists, &cursor)
            .map_err(|reason| err(ErrorCode::HostRejected, reason))?
            .ok_or_else(|| err(ErrorCode::NotFound, "no such file in the file set"))?;
        seen += lists[0]["fileList"].as_array().map_or(0, Vec::len);
    }
    Err(err(
        ErrorCode::LimitExceeded,
        format!("the file is not among the first {seen} entries of the file set"),
    ))
}

/// Matches a file by name, or by its position inside one folder whose page starts at `offset`.
fn pick_flash_file<'a>(
    lists: &'a [Value],
    pick: &FlashFilePick,
    offset: usize,
) -> Option<&'a Value> {
    for list in lists.iter().filter_map(|l| l["fileList"].as_array()) {
        let found = match pick {
            FlashFilePick::Name { name } => list.iter().find(|f| f["name"].as_str() == Some(name)),
            FlashFilePick::Index { index } => (*index as usize)
                .checked_sub(offset)
                .and_then(|i| list.get(i)),
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Where the page after this one starts, or `None` once the host says the listing ended.
fn next_flash_cursor(lists: &[Value], cursor: &Value) -> Result<Option<Value>, &'static str> {
    let Some(list) = lists.first() else {
        return Ok(None);
    };
    let next = &list["paginationInfo"];
    let advances = next.as_object().is_some_and(|c| !c.is_empty()) && next != cursor;
    match list["isEnd"].as_bool() {
        Some(true) => Ok(None),
        Some(false) if advances => Ok(Some(next.clone())),
        _ => Err("the host listed only part of the file set, without the file"),
    }
}

async fn send_flash(
    ctx: &ExtCtx<'_>,
    fileset_id: String,
    target: ConversationId,
) -> Result<Value, ControlReply> {
    let (dest_uid, dest_type) = match target {
        ConversationId::Group { group_id } => (group_id.to_string(), DEST_GROUP),
        ConversationId::Private { uin } => {
            let uid = user_uid(ctx, uin).await?;
            let friend = svc_value(ctx.bridge, "buddy", "isBuddy", vec![json!(uid)]).await?;
            let kind = if friend == Value::Bool(false) {
                DEST_STRANGER
            } else {
                DEST_FRIEND
            };
            (uid, kind)
        }
    };
    let req = json!({ "fileSetId": fileset_id, "targets": [{ "destUid": dest_uid, "destType": dest_type }] });
    flash(ctx, "sendFlashTransferMsg", vec![req]).await
}

async fn create_flash_task(
    ctx: &ExtCtx<'_>,
    files: &[String],
    name: &str,
    thumb: Option<&str>,
    validity_secs: u64,
) -> Result<Value, ControlReply> {
    let (Some(uid), Some(uin)) = (ctx.self_uid, ctx.self_uin) else {
        return Err(err(ErrorCode::NotReady, "account not logged in"));
    };
    refuse_watch_folders(ctx, files)?;
    let entries = files.len() + usize::from(thumb.is_some());
    let mut stage = TransferStage::open(ctx.media_cfg, entries).map_err(stage_failure)?;
    let mut uploads = Vec::with_capacity(files.len());
    for source in files {
        uploads.push(stage_flash_entry(ctx, &mut stage, source).await?);
    }
    let cover = flash_cover(ctx, &mut stage, &uploads, thumb).await?;
    let paths: Vec<&str> = uploads.iter().map(|u| u.host_path.as_str()).collect();
    let req = json!({
        "scene": FLASH_SCENE, "name": name,
        "uploaders": [{ "uin": uin.to_string(), "nickname": ctx.self_nick, "uid": uid, "sendEntrance": "" }],
        "permission": { "code": 0 }, "coverPath": cover, "paths": paths, "excludePaths": [],
        "expireLeftTime": 0, "isNeedDelDeviceInfo": false, "isNeedDelLocation": false,
        "coverOriginalInfos": [{ "path": paths.first().copied().unwrap_or_default(), "thumbnailPath": cover }],
        "uploadSceneType": UPLOAD_SCENE_FILE_SELECTOR,
        "detectPrivacyInfoResult": { "exists": false, "allDetectResults": {} },
        "announcement": { "announcementSegments": [], "modifyTime": "", "avatarUrl": "" },
        "albumFilePathList": [], "validitySeconds": validity_secs,
    });
    let args = vec![json!(now_millis()), req];
    let reply = flash(ctx, "createFlashTransferUploadTask", args).await?;
    keep_for_host(ctx, stage);
    Ok(reply)
}

/// A staged entry and the path under which the host opens it.
struct FlashUpload {
    copy: PathBuf,
    host_path: String,
}

async fn stage_flash_entry(
    ctx: &ExtCtx<'_>,
    stage: &mut TransferStage,
    source: &str,
) -> Result<FlashUpload, ControlReply> {
    let copied = if is_upload_folder(source, ctx.media_cfg) {
        stage.add_folder(source, "", ctx.media_cfg).await
    } else {
        stage.add_file(source, ctx.media()).await
    };
    let copy = copied.map_err(stage_failure)?;
    let host_path = host_path(ctx, &copy).await?;
    Ok(FlashUpload { copy, host_path })
}

/// The host draws no cover itself, so a lone image or video supplies its own.
async fn flash_cover(
    ctx: &ExtCtx<'_>,
    stage: &mut TransferStage,
    uploads: &[FlashUpload],
    thumb: Option<&str>,
) -> Result<String, ControlReply> {
    if let Some(source) = thumb {
        let added = stage.add_file(source, ctx.media()).await;
        return host_path(ctx, &added.map_err(stage_failure)?).await;
    }
    let [only] = uploads else {
        return Ok(String::new());
    };
    if sniff_file_image_header(&only.copy).is_some() {
        return Ok(only.host_path.clone());
    }
    let frame = stage.dir.path().join("cover.jpg");
    if !extract_first_frame(&only.copy, &frame).await {
        return Ok(String::new());
    }
    host_path(ctx, &frame).await
}

async fn send_online_file(
    ctx: &ExtCtx<'_>,
    user_id: u64,
    source: &str,
    name: &str,
) -> Result<Value, ControlReply> {
    let peer = c2c_peer(ctx, user_id).await?;
    let mut stage = TransferStage::open(ctx.media_cfg, 1).map_err(stage_failure)?;
    let added = stage.add_file(source, ctx.media()).await;
    let copy = added.map_err(stage_failure)?;
    let path = host_path(ctx, &copy).await?;
    let staged_name = copy.file_name().unwrap_or_default().to_string_lossy();
    let shown = if name.is_empty() { &staged_name } else { name };
    let args = vec![peer, json!(path), json!(shown)];
    let reply = svc_value(ctx.bridge, "helper", "sendOnlineFile", args).await?;
    keep_for_host(ctx, stage);
    Ok(reply)
}

async fn send_online_folder(
    ctx: &ExtCtx<'_>,
    user_id: u64,
    source: &str,
    name: &str,
) -> Result<Value, ControlReply> {
    if ctx.bridge.remote_files() {
        return Err(watch_folder_refusal());
    }
    let peer = c2c_peer(ctx, user_id).await?;
    let mut stage = TransferStage::open(ctx.media_cfg, 0).map_err(stage_failure)?;
    let added = stage.add_folder(source, name, ctx.media_cfg).await;
    let copy = added.map_err(stage_failure)?;
    let path = host_path(ctx, &copy).await?;
    let shown = copy.file_name().unwrap_or_default().to_string_lossy();
    let args = vec![peer, json!(path), json!(shown)];
    let reply = svc_value(ctx.bridge, "helper", "sendOnlineFolder", args).await?;
    keep_for_host(ctx, stage);
    Ok(reply)
}

fn refuse_watch_folders(ctx: &ExtCtx<'_>, sources: &[String]) -> Result<(), ControlReply> {
    if !ctx.bridge.remote_files() {
        return Ok(());
    }
    for source in sources {
        if is_upload_folder(source, ctx.media_cfg) {
            return Err(watch_folder_refusal());
        }
    }
    Ok(())
}

fn watch_folder_refusal() -> ControlReply {
    err(
        ErrorCode::Unsupported,
        "the watch bridge relays single files only, so a folder cannot reach the host; send the files one at a time",
    )
}

/// The copies one transfer hands to the host, all charged to a single budget.
struct TransferStage {
    dir: StageDir,
    budget: StageBudget,
    slots: usize,
}

impl TransferStage {
    /// Refuses too many entries before anything is copied.
    fn open(cfg: &MediaConfig, entries: usize) -> Result<Self, EngineError> {
        let mut budget = StageBudget::per_request(cfg);
        budget.take_files(entries)?;
        let dir = StageDir::for_transfer(cfg)?;
        Ok(Self {
            dir,
            budget,
            slots: 0,
        })
    }

    async fn add_file(
        &mut self,
        source: &str,
        media: MediaCtx<'_>,
    ) -> Result<PathBuf, EngineError> {
        let slot = self.next_slot()?;
        let staged = stage_file_within(source, media, &mut self.budget).await?;
        let name = staged
            .name
            .clone()
            .or_else(|| plain_file_name(&staged.path))
            .ok_or_else(|| EngineError::NotFound("the upload has no file name".into()))?;
        staged.settle_in(&slot, &name)
    }

    async fn add_folder(
        &mut self,
        source: &str,
        name: &str,
        cfg: &MediaConfig,
    ) -> Result<PathBuf, EngineError> {
        let slot = self.next_slot()?;
        copy_upload_folder(source, name, &slot, cfg, &mut self.budget).await
    }

    /// The host names entries after their paths, so equal names need folders of their own.
    fn next_slot(&mut self) -> Result<PathBuf, EngineError> {
        let slot = self.dir.path().join(self.slots.to_string());
        fs::create_dir(&slot)?;
        self.slots += 1;
        Ok(slot)
    }
}

/// A watch host reads relayed copies, so only a shared filesystem needs the local ones kept.
fn keep_for_host(ctx: &ExtCtx<'_>, stage: TransferStage) {
    if !ctx.bridge.remote_files() {
        stage.dir.linger();
    }
}

async fn host_path(ctx: &ExtCtx<'_>, copy: &Path) -> Result<String, ControlReply> {
    relay_file(ctx.bridge, copy)
        .await
        .map_err(|e| err(ErrorCode::BridgeFailed, e.to_string()))
}

pub(crate) fn stage_failure(error: EngineError) -> ControlReply {
    let code = match error {
        EngineError::MediaTooLarge(_) | EngineError::TooManyFiles(_) => ErrorCode::LimitExceeded,
        EngineError::NotReady(_) => ErrorCode::NotReady,
        EngineError::NotFound(_) | EngineError::Decode(_) => ErrorCode::InvalidArgument,
        _ => ErrorCode::Internal,
    };
    err(code, error.to_string())
}

async fn user_uid(ctx: &ExtCtx<'_>, uin: u64) -> Result<String, ControlReply> {
    resolve_uin_to_uid(ctx.store, ctx.bridge, uin)
        .await
        .ok_or_else(|| err(ErrorCode::NotFound, format!("user {uin} not found")))
}

async fn c2c_peer(ctx: &ExtCtx<'_>, uin: u64) -> Result<Value, ControlReply> {
    let uid = user_uid(ctx, uin).await?;
    Ok(json!({ "chatType": C2C, "peerUid": uid, "guildId": "" }))
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext_chat_tools::tests::Fixture;

    fn folder_lists() -> [Value; 2] {
        [
            json!({ "fileList": [{ "name": "a.txt" }] }),
            json!({ "fileList": [{ "name": "b.txt" }, { "name": "c.txt" }] }),
        ]
    }

    #[test]
    fn file_set_entries_are_picked_by_name_or_folder_position() {
        let c = json!({ "name": "c.txt" });
        let by_name = FlashFilePick::Name {
            name: "c.txt".into(),
        };
        assert_eq!(pick_flash_file(&folder_lists(), &by_name, 0), Some(&c));
        let second = FlashFilePick::Index { index: 1 };
        assert_eq!(pick_flash_file(&folder_lists(), &second, 0), Some(&c));
        let missing = FlashFilePick::Index { index: 2 };
        assert_eq!(pick_flash_file(&folder_lists(), &missing, 0), None);
    }

    #[test]
    fn file_list_failures_inside_rsp_are_errors() {
        let ok = json!({ "rsp": { "result": 0, "fileLists": [] } });
        assert_eq!(
            file_list_response(ok),
            Ok(json!({ "result": 0, "fileLists": [] }))
        );
        let failed = json!({ "rsp": { "result": 5, "errMs": "gone" } });
        assert_eq!(
            file_list_response(failed),
            Err("getFileList failed: 5 gone".into())
        );
        assert!(file_list_response(json!({})).is_err());
    }

    #[test]
    fn a_listing_that_cannot_go_on_is_an_error() {
        let start = json!({});
        let ended = [json!({ "isEnd": true, "paginationInfo": {} })];
        assert_eq!(next_flash_cursor(&ended, &start), Ok(None));
        let more = [json!({ "isEnd": false, "paginationInfo": { "p": 1 } })];
        let second = json!({ "p": 1 });
        assert_eq!(next_flash_cursor(&more, &start), Ok(Some(second.clone())));
        assert!(next_flash_cursor(&more, &second).is_err());
        for stuck in [
            json!({ "isEnd": false, "paginationInfo": {} }),
            json!({ "paginationInfo": { "p": 1 } }),
        ] {
            assert!(next_flash_cursor(&[stuck], &start).is_err());
        }
    }

    fn code(reply: &ControlReply) -> Option<ErrorCode> {
        match reply {
            ControlReply::Err { code, .. } => Some(*code),
            ControlReply::Ok(_) => None,
        }
    }

    fn paged_host(method: &str, args: &[Value]) -> Value {
        if method == "startFileTransferUrl" {
            return json!({ "result": 0, "url": args[0]["link"] });
        }
        let list = if args[0]["reqInfos"][0]["paginationInfo"] == json!({}) {
            json!({ "isEnd": false, "paginationInfo": { "after": "b" }, "fileList": [
                { "name": "a", "link": "https://h/a" }, { "name": "b", "link": "https://h/b" },
            ] })
        } else {
            json!({ "isEnd": true, "paginationInfo": {}, "fileList": [
                { "name": "c", "link": "https://h/c" }, { "name": "d", "link": "https://h/d" },
            ] })
        };
        json!({ "rsp": { "result": 0, "fileLists": [list] } })
    }

    async fn link(fx: &Fixture, pick: FlashFilePick) -> ControlReply {
        let fileset_id = "fs1".to_owned();
        let action = TransferAction::FlashFileUrl { fileset_id, pick };
        execute_transfer(&fx.ctx(), action).await
    }

    #[tokio::test]
    async fn links_are_found_on_later_pages_of_the_listing() {
        let fx = Fixture::new("flash_pages", paged_host).await;
        for (pick, url) in [
            (FlashFilePick::Index { index: 1 }, "https://h/b"),
            (FlashFilePick::Index { index: 3 }, "https://h/d"),
            (FlashFilePick::Name { name: "c".into() }, "https://h/c"),
        ] {
            let value = json!({ "transferUrl": url });
            let expected = ControlReply::Ok(ControlData::Json { value });
            assert_eq!(link(&fx, pick).await, expected);
        }
        let past_the_end = link(&fx, FlashFilePick::Index { index: 4 }).await;
        assert_eq!(code(&past_the_end), Some(ErrorCode::NotFound));
        fx.finish();
    }

    fn flash_host(method: &str, _args: &[Value]) -> Value {
        match method {
            "isBuddy" => json!(false),
            "createFlashTransferUploadTask" => {
                json!({ "result": 0, "createFlashTransferResult": { "fileSetId": "fs1" } })
            }
            _ => json!({ "errCode": 0 }),
        }
    }

    #[tokio::test]
    async fn flash_messages_reach_strangers_as_temporary_chats() {
        let fx = Fixture::new("flash_send", flash_host).await;
        fx.store
            .identities()
            .put(&[("u_x".into(), 5)])
            .expect("put");
        for target in [
            ConversationId::Private { uin: 5 },
            ConversationId::Group { group_id: 9 },
        ] {
            let action = TransferAction::SendFlash {
                fileset_id: "fs1".into(),
                target,
            };
            let reply = execute_transfer(&fx.ctx(), action).await;
            assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
        }
        let sends: Vec<Value> = fx
            .calls()
            .into_iter()
            .filter(|(m, _)| m == "sendFlashTransferMsg")
            .map(|(_, args)| args[0]["targets"][0].clone())
            .collect();
        let stranger = json!({ "destUid": "u_x", "destType": DEST_STRANGER });
        let group = json!({ "destUid": "9", "destType": DEST_GROUP });
        assert_eq!(sends, vec![stranger, group]);
        fx.finish();
    }

    fn upload_dir(fx: &Fixture) -> PathBuf {
        fx.cfg.upload_dir.clone().expect("upload dir")
    }

    fn cached_entries(fx: &Fixture) -> usize {
        let cache = fx.cfg.cache_dir.as_deref().expect("cache dir");
        fs::read_dir(cache).expect("ls").count()
    }

    fn flash_task(files: &[&Path], thumb: Option<&Path>) -> TransferAction {
        TransferAction::CreateFlashTask {
            files: files.iter().map(|f| f.display().to_string()).collect(),
            name: "set".into(),
            thumb: thumb.map(|t| t.display().to_string()),
            validity_secs: 60,
        }
    }

    async fn flash_request(fx: &Fixture, action: TransferAction) -> Value {
        let reply = execute_transfer(&fx.ctx(), action).await;
        assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
        fx.calls().pop().expect("host call").1[1].clone()
    }

    #[tokio::test]
    async fn flash_uploads_keep_file_names_and_outlive_the_call() {
        let fx = Fixture::local("flash_upload", flash_host).await;
        let first = upload_dir(&fx).join("report.pdf");
        let album = upload_dir(&fx).join("album");
        fs::create_dir_all(&album).expect("mkdir");
        fs::write(&first, b"first").expect("write");
        fs::write(album.join("report.pdf"), b"second").expect("write");
        let files = [&first, &album.join("report.pdf"), &album];
        let req = flash_request(&fx, flash_task(&files.map(PathBuf::as_path), None)).await;
        let sent = |i: usize| PathBuf::from(req["paths"][i].as_str().expect("path"));
        assert!(sent(0).ends_with("report.pdf") && sent(1).ends_with("report.pdf"));
        assert_eq!(fs::read(sent(0)).expect("first"), b"first");
        assert_eq!(fs::read(sent(1)).expect("second"), b"second");
        assert!(sent(2).ends_with("album"));
        assert_eq!(
            fs::read(sent(2).join("report.pdf")).expect("album"),
            b"second"
        );
        assert_eq!(req["uploaders"][0]["uid"], "u_self");
        assert_eq!(req["validitySeconds"], 60);
        assert_eq!(req["coverPath"], "");
        fx.finish();
    }

    #[tokio::test]
    async fn a_lone_image_is_its_own_cover() {
        let fx = Fixture::local("flash_cover", flash_host).await;
        let image = upload_dir(&fx).join("a.png");
        let header = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03";
        fs::write(&image, header).expect("write");
        let req = flash_request(&fx, flash_task(&[&image], None)).await;
        assert!(req["coverPath"].as_str().expect("cover").ends_with("a.png"));
        assert_eq!(req["coverPath"], req["paths"][0]);
        fx.finish();
    }

    #[tokio::test]
    async fn flash_uploads_over_the_request_limits_leave_nothing_behind() {
        let fx = Fixture::local("flash_limits", flash_host).await;
        let file = upload_dir(&fx).join("a.bin");
        fs::write(&file, vec![0u8; 1000]).expect("write");
        let cases = [
            (1001, None, ErrorCode::LimitExceeded),
            (11, None, ErrorCode::LimitExceeded),
            (10, Some(file.as_path()), ErrorCode::LimitExceeded),
        ];
        for (count, thumb, expected) in cases {
            let action = flash_task(&vec![file.as_path(); count], thumb);
            let reply = execute_transfer(&fx.ctx(), action).await;
            assert_eq!(code(&reply), Some(expected), "{count}");
            assert_eq!(cached_entries(&fx), 0, "{count}");
        }
        assert!(fx.calls().is_empty());
        fx.finish();
    }

    fn online_host(_method: &str, _args: &[Value]) -> Value {
        json!({ "msgId": "m1", "elementId": "e1" })
    }

    fn online_folder(fx: &Fixture) -> (TransferAction, PathBuf) {
        fx.store
            .identities()
            .put(&[("u_x".into(), 5)])
            .expect("put");
        let pics = upload_dir(fx).join("pics");
        fs::create_dir_all(&pics).expect("mkdir");
        fs::write(pics.join("a.txt"), b"a").expect("write");
        let action = TransferAction::SendOnlineFolder {
            user_id: 5,
            folder: pics.to_string_lossy().into_owned(),
            name: "trip".into(),
        };
        (action, pics)
    }

    #[tokio::test]
    async fn online_transfers_hand_the_host_a_private_copy() {
        let fx = Fixture::local("online_send", online_host).await;
        let (folder, pics) = online_folder(&fx);
        let file = TransferAction::SendOnlineFile {
            user_id: 5,
            file: pics.join("a.txt").to_string_lossy().into_owned(),
            name: String::new(),
        };
        let cache = fs::canonicalize(fx.cfg.cache_dir.as_deref().expect("cache")).expect("canon");
        for (action, method, inner, shown) in [
            (folder, "sendOnlineFolder", Some("a.txt"), "trip"),
            (file, "sendOnlineFile", None, "a.txt"),
        ] {
            let reply = execute_transfer(&fx.ctx(), action).await;
            assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
            let (called, args) = fx.calls().pop().expect("host call");
            assert_eq!(called, method);
            assert_eq!(args[0]["peerUid"], "u_x");
            let sent = Path::new(args[1].as_str().expect("path"));
            let staged = sent.strip_prefix(&cache).expect("inside the cache");
            assert!(staged.to_string_lossy().starts_with("dir_"), "{staged:?}");
            assert!(sent.ends_with(shown), "{staged:?}");
            let copy = inner.map_or_else(|| sent.to_path_buf(), |name| sent.join(name));
            assert_eq!(fs::read(copy).expect("copy"), b"a");
            assert_eq!(args[2], shown);
        }
        fx.finish();
    }

    #[tokio::test]
    async fn watch_hosts_refuse_folders_before_staging() {
        let fx = Fixture::new("online_folder_watch", online_host).await;
        let (folder, pics) = online_folder(&fx);
        let file = pics.join("a.txt");
        for action in [folder, flash_task(&[&file, &pics], None)] {
            let reply = execute_transfer(&fx.ctx(), action).await;
            assert_eq!(code(&reply), Some(ErrorCode::Unsupported));
        }
        assert!(fx.calls().is_empty());
        assert_eq!(cached_entries(&fx), 0);
        fx.finish();
    }

    fn refusing_host(_method: &str, _args: &[Value]) -> Value {
        json!({ "result": 7, "errMsg": "quota" })
    }

    #[tokio::test]
    async fn refused_flash_uploads_drop_their_staged_copies() {
        let fx = Fixture::local("flash_refused", refusing_host).await;
        let file = upload_dir(&fx).join("a.bin");
        fs::write(&file, b"x").expect("write");
        let reply = execute_transfer(&fx.ctx(), flash_task(&[&file], None)).await;
        assert_eq!(code(&reply), Some(ErrorCode::HostRejected));
        assert_eq!(fx.calls().len(), 1);
        assert_eq!(cached_entries(&fx), 0);
        fx.finish();
    }
}
