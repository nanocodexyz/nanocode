use std::collections::HashMap;

use super::*;
use crate::client::responses::FunctionOutputContent as F;
use nanocode_durability::{agent_store_error, base64_data_url};
use nanocode_image::ImageWindow;

enum Rewrite {
    Omit(String),
    Inline(Box<str>),
}

fn images(item: &ResponseItem) -> Vec<&str> {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .filter_map(|p| match p {
                ContentItem::InputImage { image_url, .. } => Some(&**image_url),
                ContentItem::InputImageFile { file_id, .. } => Some(&**file_id),
                _ => None,
            })
            .collect(),
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => c
            .iter()
            .filter_map(|p| match p {
                F::InputImage { image_url, .. } => Some(&**image_url),
                F::InputImageFile { file_id, .. } => Some(&**file_id),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn rewrite(item: &mut ResponseItem, mut f: impl FnMut(&str) -> Option<Rewrite>) {
    match item {
        ResponseItem::Message { content, .. } => {
            for p in content {
                let rw = match p {
                    ContentItem::InputImage { image_url, .. } => f(image_url),
                    ContentItem::InputImageFile { file_id, .. } => f(file_id),
                    _ => continue,
                };
                match (rw, p) {
                    (Some(Rewrite::Omit(t)), p) => *p = ContentItem::InputText { text: t.into() },
                    (Some(Rewrite::Inline(u)), ContentItem::InputImage { image_url, .. }) => {
                        *image_url = u
                    }
                    _ => {}
                }
            }
        }
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(c),
            ..
        } => {
            for p in c {
                let rw = match p {
                    F::InputImage { image_url, .. } => f(image_url),
                    F::InputImageFile { file_id, .. } => f(file_id),
                    _ => continue,
                };
                match (rw, p) {
                    (Some(Rewrite::Omit(t)), p) => *p = F::InputText { text: t.into() },
                    (Some(Rewrite::Inline(u)), F::InputImage { image_url, .. }) => *image_url = u,
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn rewrite_history(
    history: &RequestHistory,
    start: usize,
    continued: bool,
    mut f: impl FnMut(&str) -> Option<Rewrite>,
) -> RequestHistory {
    let items = history
        .full()
        .iter_from(start)
        .cloned()
        .map(|mut i| {
            rewrite(&mut i, &mut f);
            i
        })
        .collect();
    let mut sent = history.clone();
    sent.replace_from(start, items, continued);
    sent
}

pub(super) fn evict_images(history: &RequestHistory, model: Model) -> RequestHistory {
    let limit = match model {
        Model::Glm53 | Model::Kimi | Model::Mimo | Model::Custom(_)
            if model.as_str().starts_with("@cf/") =>
        {
            ImageWindow::WORKERS_AI_GATEWAY
        }
        Model::Glm53 | Model::Kimi | Model::Mimo | Model::Custom(_) => ImageWindow::GATEWAY,
        _ => ImageWindow::CODEX,
    };
    let full = history.full();
    let Some(start) = full.images_before(full.len()).1 else {
        return history.clone();
    };
    let (sent_before, _) = full.images_before(history.incremental_start());
    let mut bounded: Vec<_> = full
        .iter_from(start)
        .flat_map(images)
        .map(|img| {
            let rw = base64_data_url(img).and_then(|(_, data)| {
                Some(match limit.bound(data)? {
                    Ok((d, mt)) => {
                        Rewrite::Inline(format!("data:{mt};base64,{d}").into_boxed_str())
                    }
                    Err(t) => Rewrite::Omit(t.to_owned()),
                })
            });
            (img.len(), rw)
        })
        .collect();
    let sizes: Vec<usize> = bounded
        .iter()
        .map(|(sz, rw)| match rw {
            Some(Rewrite::Inline(u)) => u.len(),
            Some(Rewrite::Omit(_)) => 0,
            None => *sz,
        })
        .collect();
    let evicted = limit.evicted_sizes(&sizes);
    let (mut ordinal, mut changed) = (0, false);
    let continued = limit.evicted_sizes(&sizes[..sent_before.min(sizes.len())]) == evicted;
    let sent = rewrite_history(history, start, continued, |img| {
        ordinal += 1;
        let rw = if ordinal <= evicted {
            Some(Rewrite::Omit(limit.omitted(img)))
        } else {
            bounded[ordinal - 1].1.take()
        };
        changed |= rw.is_some();
        rw
    });
    if changed { sent } else { history.clone() }
}

pub(super) fn omit_images(history: &RequestHistory) -> Option<RequestHistory> {
    let start = history.full().images_before(history.full().len()).1?;
    Some(rewrite_history(history, start, false, |_| {
        Some(Rewrite::Omit(
            "[image omitted after the provider rejected its data]".into(),
        ))
    }))
}

pub(super) async fn inline_images(
    limit: &ImageHistory,
    history: RequestHistory,
) -> Result<RequestHistory> {
    let full = history.full();
    let (_, Some(first)) = full.images_before(full.len()) else {
        return Ok(history);
    };
    let (mut start, mut loaded) = (None, HashMap::new());
    for (offset, item) in full.iter_from(first).enumerate() {
        for url in images(item) {
            if !loaded.contains_key(url)
                && let Some(data) = limit.inline(url).await.map_err(agent_store_error)?
            {
                start.get_or_insert(first + offset);
                loaded.insert(url.to_owned(), data.into_boxed_str());
            }
        }
    }
    let Some(start) = start else {
        return Ok(history);
    };
    Ok(rewrite_history(&history, start, true, |url| {
        loaded.get(url).cloned().map(Rewrite::Inline)
    }))
}
