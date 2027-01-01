use super::history::{History, HistoryMessage};
use crate::durability_rt::{BlobUrl, agent_store_error, base64_data_url};
use crate::prompt::{IMAGE_UNPROCESSABLE, IMAGE_URL_UNSUPPORTED, ImageResolution, prepare_base64};
use crate::sim::{Mutation::BlobImageSizeUsesUrlLen, mutated};
use crate::{ContentBlock, Message as CrateMessage, ToolResultContent, WireCache, WireMessage};
use nanocode_agent_core::NanocodeError;
use nanocode_backend_claude_client::Message as ClientMessage;
use nanocode_sync::Atom;
use nanocode_tool_host::image::{ImageHistory, ImageWindow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::result::Result as StdResult;

#[derive(Clone)]
enum Rewrite {
    Omit(String),
    Inline(Value),
}
fn text_block(block: &Value, text: &str) -> Value {
    let mut out = json!({"type": "text", "text": text});
    if let Some(c) = block.get("cache_control") {
        out["cache_control"] = c.clone();
    }
    out
}
fn is_blob(s: &Value) -> bool {
    s["url"].as_str().is_some_and(BlobUrl::is_blob_url)
}
async fn resolve_blob(images: &ImageHistory, url: &str) -> StdResult<Rewrite, NanocodeError> {
    let raw = images.inline(url).await.map_err(agent_store_error)?;
    Ok(match raw.as_deref().and_then(base64_data_url) {
        Some((mt, d)) => Rewrite::Inline(json!({"type": "base64", "media_type": mt, "data": d})),
        None => Rewrite::Omit(IMAGE_UNPROCESSABLE.to_owned()),
    })
}
pub(super) async fn prepare_tool_images(
    content: &mut ToolResultContent,
    resolution: ImageResolution,
    images: &ImageHistory,
) -> StdResult<(), NanocodeError> {
    prepare_tool_images_tracking(content, resolution, images, None).await
}
pub(super) async fn prepare_tool_images_tracking(
    content: &mut ToolResultContent,
    res: ImageResolution,
    images: &ImageHistory,
    blob_sizes: Option<&Atom<HashMap<String, usize>>>,
) -> StdResult<(), NanocodeError> {
    let ToolResultContent::Blocks(blocks) = content else {
        return Ok(());
    };
    for b in blocks.iter_mut().filter(|b| b["type"] == "image") {
        match b["source"]["type"].as_str() {
            Some("url") if is_blob(&b["source"]) && images.is_inlined() => {
                let url = b["source"]["url"].as_str().unwrap_or_default();
                match resolve_blob(images, url).await? {
                    Rewrite::Inline(src) => b["source"] = src,
                    Rewrite::Omit(t) => *b = text_block(b, &t),
                }
            }
            Some("url") if is_blob(&b["source"]) => {}
            Some("url") => *b = json!({"type": "text", "text": IMAGE_URL_UNSUPPORTED}),
            Some("base64") => {
                let raw = b["source"]["data"].take();
                match prepare_base64(raw.as_str().unwrap_or_default(), res).await {
                    Ok((data, mt)) => {
                        let url = format!("data:{mt};base64,{data}");
                        b["source"] = if let Some(blob) =
                            images.store(&url).await.map_err(agent_store_error)?
                        {
                            if let Some(sz) = blob_sizes {
                                sz.update(|m| m.insert(blob.clone(), data.len()));
                            }
                            json!({"type": "url", "url": blob})
                        } else {
                            json!({"type": "base64", "media_type": mt, "data": data})
                        };
                    }
                    Err(omission) => *b = json!({"type": "text", "text": omission}),
                }
            }
            _ => {}
        }
    }
    Ok(())
}
fn reference(s: &Value) -> String {
    match s["type"].as_str() {
        Some("base64") => format!("data:{}", s["media_type"].as_str().unwrap_or("image")),
        Some("url") => s["url"].as_str().unwrap_or_default().to_owned(),
        Some("file") => s["file_id"].as_str().unwrap_or_default().to_owned(),
        _ => s.to_string(),
    }
}
fn sources<'a>(msg: &'a CrateMessage, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    msg.content.iter().flat_map(move |block| match block {
        ContentBlock::Image { source, .. } if kind == "image" => vec![source],
        ContentBlock::Document { source, .. } if kind == "document" => vec![source],
        ContentBlock::ToolResult {
            content: ToolResultContent::Blocks(b),
            ..
        } => b
            .iter()
            .filter(|x| x["type"] == kind)
            .map(|x| &x["source"])
            .collect(),
        _ => Vec::new(),
    })
}
pub(super) fn message_images(message: &CrateMessage) -> usize {
    sources(message, "image").count()
}
fn image_total(m: &HistoryMessage) -> usize {
    m.mentions("image")
        .then(|| sources(&m.view(), "image").count())
        .unwrap_or(0)
}
fn source_bytes(s: &Value, blobs: Option<&HashMap<String, usize>>) -> usize {
    match s["type"].as_str() {
        Some("base64") => s["data"].as_str().map_or(0, str::len),
        Some("url") => {
            let u = s["url"].as_str().unwrap_or_default();
            let use_blob = !mutated(BlobImageSizeUsesUrlLen) && BlobUrl::is_blob_url(u);
            use_blob
                .then(|| blobs.and_then(|m| m.get(u)).copied())
                .flatten()
                .unwrap_or(u.len())
        }
        _ => 0,
    }
}
fn blob_urls(msgs: &[HistoryMessage]) -> Vec<String> {
    let mut urls = Vec::new();
    for m in msgs.iter().filter(|m| m.image_count(image_total) > 0) {
        for s in sources(&m.view(), "image") {
            if let Some(u) = s["url"].as_str().filter(|_| is_blob(s))
                && !urls.iter().any(|x| x == u)
            {
                urls.push(u.to_owned());
            }
        }
    }
    urls
}
pub(super) async fn hydrate_blob_sizes(
    images: &ImageHistory,
    messages: &[HistoryMessage],
    blob_sizes: &Atom<HashMap<String, usize>>,
) -> StdResult<(), NanocodeError> {
    if mutated(BlobImageSizeUsesUrlLen) {
        return Ok(());
    }
    let urls = blob_urls(messages);
    let missing: Vec<_> =
        blob_sizes.read(|k| urls.into_iter().filter(|u| !k.contains_key(u)).collect());
    if missing.is_empty() {
        return Ok(());
    }
    let mut res = Vec::with_capacity(missing.len());
    for url in missing {
        let raw = images.inline(&url).await.map_err(agent_store_error)?;
        if let Some((_, d)) = raw.as_deref().and_then(base64_data_url) {
            res.push((url, d.len()));
        }
    }
    if !res.is_empty() {
        blob_sizes.update(|k| k.extend(res.iter().cloned()));
    }
    Ok(())
}
fn rewrite(m: &mut HistoryMessage, k: &str, mut f: impl FnMut(&Value) -> Option<Rewrite>) -> bool {
    if !m.mentions(k) {
        return false;
    }
    let reps: Vec<_> = sources(&m.view(), k).map(&mut f).collect();
    if reps.iter().all(Option::is_none) {
        return false;
    }
    let mut it = reps.into_iter();
    let txt = |text, extra: &mut _| ContentBlock::Text {
        text,
        extra: std::mem::take(extra),
    };
    for block in &mut m.make_mut().content {
        match block {
            ContentBlock::Image { source, extra } if k == "image" => match it.next().flatten() {
                Some(Rewrite::Omit(t)) => *block = txt(t, extra),
                Some(Rewrite::Inline(v)) => *source = v,
                None => {}
            },
            ContentBlock::Document { extra, .. } if k == "document" => {
                if let Some(Rewrite::Omit(t)) = it.next().flatten() {
                    *block = txt(t, extra);
                }
            }
            ContentBlock::ToolResult {
                content: ToolResultContent::Blocks(bs),
                ..
            } => {
                for b in bs.iter_mut().filter(|b| b["type"] == k) {
                    match it.next().flatten() {
                        Some(Rewrite::Omit(t)) => *b = text_block(b, &t),
                        Some(Rewrite::Inline(v)) => b["source"] = v,
                        None => {}
                    }
                }
            }
            _ => {}
        }
    }
    true
}
fn omit(ms: &mut [HistoryMessage], k: &str, sel: impl Fn(&Value) -> bool, note: &str) -> bool {
    ms.iter_mut().fold(false, |hit, m| {
        rewrite(m, k, |s| sel(s).then(|| Rewrite::Omit(note.to_owned()))) | hit
    })
}
pub(super) fn omit_images(messages: &mut [HistoryMessage]) -> bool {
    omit(
        messages,
        "image",
        |_| true,
        "[image omitted after the provider rejected its data]",
    )
}
pub(super) fn omit_documents(messages: &mut [HistoryMessage]) -> bool {
    omit(
        messages,
        "document",
        |_| true,
        "[document omitted after the provider returned an empty reply]",
    )
}
pub(super) fn omit_refused_pdfs(messages: &mut [HistoryMessage]) -> bool {
    let pdf = |s: &Value| {
        s["media_type"] == "application/pdf"
            || s["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("data:application/pdf;"))
    };
    omit(
        messages,
        "document",
        pdf,
        "[The provider rejected the PDF. Its contents are unavailable.]",
    )
}
#[doc(hidden)]
pub fn evict_images_for_sim(messages: Vec<ClientMessage>) -> ([Option<usize>; 2], usize) {
    let (kept, total, _) = evict_images_counts_for_sim(messages);
    (kept, total)
}
#[doc(hidden)]
pub fn evict_images_counts_for_sim(
    messages: Vec<ClientMessage>,
) -> ([Option<usize>; 2], usize, usize) {
    let h: History = messages.into_iter().map(HistoryMessage::from).collect();
    let (_, kept, total, evicted) = evict_images_cached(ImageWindow::WORKERS_AI, h, None);
    (kept, total, evicted)
}
pub(super) fn evict_images_cached(
    w: ImageWindow,
    msgs: History,
    cache: Option<&WireCache>,
) -> (History, [Option<usize>; 2], usize, usize) {
    evict_images_cached_with(w, msgs, cache, None)
}
pub(super) fn evict_images_cached_with(
    w: ImageWindow,
    mut msgs: History,
    cache: Option<&WireCache>,
    blobs: Option<&HashMap<String, usize>>,
) -> (History, [Option<usize>; 2], usize, usize) {
    let mut c = cache.and_then(WireCache::images_cache).unwrap_or_default();
    let known = c.known_stamped(&msgs, Some(msgs.wire_stamp()));
    c.truncate(known);
    for m in &msgs[known..] {
        let sz: Vec<_> = if m.image_count(image_total) == 0 {
            Vec::new()
        } else {
            sources(&m.view(), "image")
                .map(|s| source_bytes(s, blobs))
                .collect()
        };
        c.push_sizes(m.wire_id(), &sz);
    }
    debug_assert!((0..msgs.len()).all(|i| c.count_at(i) == msgs[i].image_count(image_total)));
    debug_assert_eq!(c.sizes().len(), c.total());
    let total = c.total();
    let (kept, evicted) = if total == 0 {
        ([None, None], 0)
    } else {
        let sz = c.sizes();
        let evicted = w.evicted_sizes(sz);
        let earlier = w.evicted_sizes(&sz[..total - c.last_non_zero()]);
        let k0 = (earlier < evicted).then(|| c.holder(earlier)).flatten();
        let k1 = (evicted > 0).then(|| c.holder(evicted)).flatten();
        let mut ord = 0;
        for m in &mut *msgs {
            if ord >= evicted {
                break;
            }
            rewrite(m, "image", |s| {
                ord += 1;
                (ord <= evicted).then(|| Rewrite::Omit(w.omitted(&reference(s))))
            });
        }
        ([k0, k1], evicted)
    };
    c.set_stamp((evicted == 0).then(|| msgs.wire_stamp()));
    if let Some(cache) = cache {
        cache.keep_images(c);
    }
    (msgs, kept, total, evicted)
}
pub(super) async fn inline_images(
    images: &ImageHistory,
    messages: &[HistoryMessage],
) -> StdResult<Option<Vec<HistoryMessage>>, NanocodeError> {
    let urls = blob_urls(messages);
    if urls.is_empty() {
        return Ok(None);
    }
    let mut loaded = HashMap::with_capacity(urls.len());
    for u in urls {
        loaded.insert(u.clone(), resolve_blob(images, &u).await?);
    }
    let mut out = messages.to_vec();
    for m in &mut out {
        rewrite(m, "image", |s| {
            s["url"].as_str().and_then(|u| loaded.get(u)).cloned()
        });
    }
    Ok(Some(out))
}
#[doc(hidden)]
pub async fn check_missing_blob_for_sim() -> StdResult<(), String> {
    let images = ImageHistory::default().inlined();
    let src = json!({"type": "url", "url": "nanocode-blob://missing-blob-id"});
    let mut content = ToolResultContent::Blocks(vec![json!({"type": "image", "source": src})]);
    let res = ImageResolution::of("claude-sonnet-4-6");
    prepare_tool_images(&mut content, res, &images)
        .await
        .map_err(|e| format!("prepare_tool_images failed: {e}"))?;
    let ToolResultContent::Blocks(b) = &content else {
        return Err("expected tool result blocks".into());
    };
    let blk = b.first().ok_or("missing tool result block")?;
    if blk["type"] != "text" || blk["text"] != IMAGE_UNPROCESSABLE {
        return Err(format!(
            "expected IMAGE_UNPROCESSABLE text block, got {blk}"
        ));
    }
    let img = ContentBlock::Image {
        source: src,
        extra: Default::default(),
    };
    let msg = HistoryMessage::folded(CrateMessage::tool_results(vec![img]), None);
    let out = inline_images(&images, &[msg])
        .await
        .map_err(|e| format!("inline_images failed: {e}"))?
        .ok_or("inline_images returned None for missing blob")?;
    match out[0].view().message().content.first() {
        Some(ContentBlock::Text { text, .. }) if text == IMAGE_UNPROCESSABLE => Ok(()),
        Some(ContentBlock::Text { text, .. }) => {
            Err(format!("expected IMAGE_UNPROCESSABLE, got {text}"))
        }
        _ => Err("expected inline_images to emit Text block for missing blob".into()),
    }
}
