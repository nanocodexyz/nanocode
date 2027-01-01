use crate::{ContentBlock, ContentBlock::ToolResult, ToolResultContent};

pub(crate) const CLEARED: &str = "[Old tool result content cleared]";
const MIN: usize = 64;

pub(super) fn result_tokens(block: &ContentBlock) -> Option<u64> {
    let ToolResult { content, .. } = block else {
        return None;
    };
    match content {
        ToolResultContent::Text(t) => text_result_tokens(t),
        ToolResultContent::Blocks(bs) => {
            let (mut c, mut tok) = (0, 0);
            for b in bs {
                let t = (b["type"] == "text").then(|| b["text"].as_str().unwrap_or(""))?;
                let r = (MIN - c) * 4;
                c = MIN.min(c + if t.len() < r { t.chars().count() } else { MIN });
                tok += super::estimate_text_tokens(t);
            }
            (c >= MIN).then_some(tok)
        }
    }
}
pub(crate) fn text_result_tokens(text: &str) -> Option<u64> {
    (text.len() >= MIN * 4 || text.chars().nth(MIN - 1).is_some())
        .then(|| super::estimate_text_tokens(text))
}
