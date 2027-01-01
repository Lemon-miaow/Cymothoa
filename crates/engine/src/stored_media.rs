//! Finds the media of stored messages by the `file` keys their segments carry.

use bridge::BridgeHandle;
use control::{MediaConfig, MediaView, MessageView};

use crate::error::EngineError;
use crate::forward::find_forward_node;
use crate::media::{LISTED_FILE_MSG_ID, fetch_listed_file, fetch_media};
use crate::store::EngineStore;

#[derive(Clone, Copy)]
pub struct MediaCtx<'a> {
    pub store: &'a EngineStore,
    pub bridge: &'a BridgeHandle,
    pub cfg: &'a MediaConfig,
}

impl<'a> MediaCtx<'a> {
    pub fn new(store: &'a EngineStore, bridge: &'a BridgeHandle, cfg: &'a MediaConfig) -> Self {
        Self { store, bridge, cfg }
    }
}

/// Serves message media first, then files known only from a group file listing.
pub(crate) async fn fetch_keyed_media(
    ctx: MediaCtx<'_>,
    file_key: &str,
) -> Result<MediaView, EngineError> {
    if let Some((native_id, element_id)) = resolve_file_key(ctx.store, file_key) {
        return fetch_message_media(ctx, native_id, &element_id).await;
    }
    fetch_unsent_media(ctx, file_key).await
}

/// Fetches the media an outbound source names, or `None` when it is a path, URL or inline data.
pub(crate) async fn fetch_named_media(
    ctx: MediaCtx<'_>,
    source: &str,
) -> Result<Option<MediaView>, EngineError> {
    if source.contains('/') {
        return Ok(None);
    }
    let Some((native_id, element_id)) = resolve_file_key(ctx.store, source) else {
        return Ok(None);
    };
    let media = fetch_message_media(ctx, native_id, &element_id).await?;
    Ok(Some(media))
}

pub(crate) async fn fetch_message_media(
    ctx: MediaCtx<'_>,
    native_msg_id: u64,
    element_id: &str,
) -> Result<MediaView, EngineError> {
    if native_msg_id == LISTED_FILE_MSG_ID {
        return fetch_unsent_media(ctx, element_id).await;
    }
    let msg = media_owner(ctx.store, native_msg_id)
        .ok_or_else(|| EngineError::NotFound("message not found".into()))?;
    fetch_media(ctx.store, ctx.bridge, ctx.cfg, &msg, element_id).await
}

async fn fetch_unsent_media(ctx: MediaCtx<'_>, file_id: &str) -> Result<MediaView, EngineError> {
    let listed = ctx
        .store
        .listed_file(file_id)
        .ok_or_else(|| EngineError::NotFound("media file is in no message or listing".into()))?;
    fetch_listed_file(ctx.bridge, ctx.cfg, file_id, &listed).await
}

fn resolve_file_key(store: &EngineStore, file_key: &str) -> Option<(u64, String)> {
    if let Some((msg_part, el_part)) = file_key.split_once(':')
        && let Ok(native_id) = msg_part.parse::<u64>()
    {
        return Some((native_id, el_part.to_string()));
    }
    if let Ok(Some(hit)) = store.messages().lookup_media_by_name(file_key) {
        return Some(hit);
    }
    let tail = file_key.rsplit('/').next().unwrap_or(file_key);
    store.messages().lookup_media_by_name(tail).ok().flatten()
}

/// Finds the message owning a media element, including nodes of expanded forward cards.
pub(crate) fn media_owner(store: &EngineStore, native_msg_id: u64) -> Option<MessageView> {
    let messages = store.messages();
    if let Some(onebot_id) = messages.onebot_id_for_native(native_msg_id).ok().flatten() {
        return messages.get_by_onebot_id(onebot_id).ok().flatten();
    }
    let owner = messages.forward_node_owner(native_msg_id).ok().flatten()?;
    let segments = find_forward_node(&owner.segments, native_msg_id)?
        .segments
        .clone();
    Some(MessageView {
        native_msg_id,
        segments,
        ..owner
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use control::{ConversationId, MessageSegment, OutSegment};

    use super::*;
    use crate::media::prepare_outbound_segments;
    use crate::media::tests::{IdleHost, split_dirs};
    use crate::store::NewMessage;

    const MD5: &str = "0cc175b9c0f1b6a831c399e269772661";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03";
    const SILK: &[u8] = b"\x02#!SILK_V3";

    fn host_file(dir: &Path, name: &str, content: &[u8]) -> Option<String> {
        let path = dir.join(name);
        fs::write(&path, content).expect("write");
        Some(path.to_string_lossy().into_owned())
    }

    fn image(element_id: &str, file_name: &str, path: Option<String>) -> MessageSegment {
        MessageSegment::Image {
            element_id: element_id.into(),
            file_name: file_name.into(),
            path,
            md5: Some(MD5.into()),
            size: PNG.len() as u64,
            is_gif: false,
            summary: None,
            sub_type: None,
        }
    }

    /// Message 70, whose media the host keeps in `dir`.
    fn received(dir: &Path) -> NewMessage {
        let segments = vec![
            image("e1", &format!("{MD5}.png"), host_file(dir, "1", PNG)),
            image("e2", "cat.png", host_file(dir, "2", PNG)),
            MessageSegment::File {
                element_id: "e3".into(),
                file_name: "../../报告.pdf".into(),
                path: host_file(dir, "3", b"pdf"),
                md5: None,
                size: 3,
                file_id: None,
            },
            MessageSegment::Record {
                element_id: "e4".into(),
                file_name: "voice.amr".into(),
                path: host_file(dir, "4", SILK),
                size: SILK.len() as u64,
                duration_sec: 1,
            },
        ];
        NewMessage {
            native_msg_id: 70,
            conversation: ConversationId::Group { group_id: 900 },
            peer_uid: "900".into(),
            peer_name: String::new(),
            sender_uin: Some(11),
            sender_uid: "u1".into(),
            sender_name: "a".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments,
        }
    }

    fn resent_image(file: &str) -> OutSegment {
        OutSegment::Image {
            path_or_url: file.into(),
            summary: None,
            sub_type: None,
        }
    }

    fn staged(segment: &OutSegment) -> (&Path, Option<&str>) {
        match segment {
            OutSegment::Image { path_or_url, .. } | OutSegment::Record { path_or_url } => {
                (Path::new(path_or_url), None)
            }
            OutSegment::File { path, name } => (Path::new(path), name.as_deref()),
            other => panic!("expected media: {other:?}"),
        }
    }

    #[tokio::test]
    async fn received_media_is_sent_again_by_the_file_of_its_segment() {
        let (base, mut cfg) = split_dirs("resend");
        cfg.upload_dir = None;
        let host = IdleHost::new();
        let ctx = host.ctx(&cfg);
        ctx.store.messages().save(&received(&base)).expect("save");
        let segments = [
            resent_image(&format!("{MD5}.png")),
            resent_image("70:e2"),
            OutSegment::File {
                path: "70:e3".into(),
                name: None,
            },
            OutSegment::Record {
                path_or_url: "70:e4".into(),
            },
        ];
        let prepared = prepare_outbound_segments(&segments, ctx).await;
        let prepared = prepared.expect("prepare");
        let expected = [
            (PNG, "png", None),
            (PNG, "png", None),
            (b"pdf".as_slice(), "pdf", Some("报告.pdf")),
            (SILK, "amr", None),
        ];
        for (segment, (content, ext, name)) in prepared.segments.iter().zip(expected) {
            let (path, shown) = staged(segment);
            assert_eq!(fs::read(path).expect("copy"), content);
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some(ext));
            assert_eq!(shown, name);
        }
        let copies: Vec<_> = prepared.segments.iter().map(|s| staged(s).0).collect();
        let copies: Vec<_> = copies.into_iter().map(Path::to_path_buf).collect();
        drop(prepared);
        assert!(copies.iter().all(|copy| !copy.exists()));
        assert!(fetch_keyed_media(ctx, "70:e2").await.is_ok());
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_path_ending_in_a_known_file_name_still_means_the_local_file() {
        let (base, cfg) = split_dirs("resend_path");
        let host = IdleHost::new();
        let ctx = host.ctx(&cfg);
        ctx.store.messages().save(&received(&base)).expect("save");
        let upload = cfg.upload_dir.as_deref().expect("upload dir");
        let local = host_file(upload, &format!("{MD5}.png"), b"local").expect("path");
        let prepared = prepare_outbound_segments(&[resent_image(&local)], ctx).await;
        let prepared = prepared.expect("prepare");
        let (copy, _) = staged(&prepared.segments[0]);
        assert_eq!(fs::read(copy).expect("copy"), b"local");
        drop(prepared);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn sender_chosen_names_and_unknown_keys_name_no_media() {
        let (base, cfg) = split_dirs("resend_unknown");
        let host = IdleHost::new();
        let ctx = host.ctx(&cfg);
        ctx.store.messages().save(&received(&base)).expect("save");
        for file in ["cat.png", "70:e9", "71:e1", "/70:e1"] {
            let refused = prepare_outbound_segments(&[resent_image(file)], ctx).await;
            assert!(matches!(refused, Err(EngineError::NotFound(_))), "{file}");
        }
        let _ = fs::remove_dir_all(&base);
    }
}
