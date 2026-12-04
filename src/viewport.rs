use crate::{
    compose::DraftSession,
    loader::{Cancellation, LoadResult, Loader},
    terminal::{WrappedText, clean_body, one_line},
};
use anyhow::{Result, ensure};
use smol::channel::Receiver;
use std::{cell::RefCell, sync::Arc};

pub struct TextPreview {
    loader: Loader<Option<PreviewRequest>, Option<TextViewport>>,
    requested: Option<(u64, PreviewRequest)>,
    visible: Option<TextViewport>,
    cache_may_exist: bool,
}

pub type PreviewResult = LoadResult<Option<TextViewport>>;

pub struct TextViewport {
    pub scroll: ScrollPosition,
    pub lines: Vec<String>,
    max_scroll: Option<usize>,
    width: u16,
    height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollPosition {
    Start(usize),
    End(usize),
}

impl Default for ScrollPosition {
    fn default() -> Self {
        Self::Start(0)
    }
}

impl ScrollPosition {
    pub fn shift(self, amount: isize) -> Self {
        match (self, amount) {
            (_, isize::MIN) => Self::Start(0),
            (_, isize::MAX) => Self::End(0),
            (Self::Start(offset), amount) => Self::Start(offset.saturating_add_signed(amount)),
            (Self::End(distance), amount) => Self::End(distance.saturating_add_signed(-amount)),
        }
    }

    pub fn clamp(self, max_scroll: usize) -> Self {
        match self {
            Self::Start(offset) => Self::Start(offset.min(max_scroll)),
            Self::End(distance) => Self::End(distance.min(max_scroll)),
        }
    }
}

#[derive(Clone)]
struct DraftContent {
    text: Arc<String>,
    attachments: Arc<Vec<String>>,
}

impl DraftContent {
    fn matches(&self, draft: &DraftSession) -> bool {
        Arc::ptr_eq(&self.text, &draft.text)
            && self
                .attachments
                .iter()
                .map(String::as_str)
                .eq(draft.attachment_names())
    }

    fn same_content(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.text, &other.text) && self.attachments == other.attachments
    }

    fn display_text(&self) -> Option<String> {
        if self.attachments.is_empty() {
            return clean_body(&self.text);
        }
        let mut text = self.text.as_ref().clone();
        for (index, name) in self.attachments.iter().enumerate() {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("Attachment {}: {}", index + 1, one_line(name)));
        }
        Some(clean_body(&text).unwrap_or(text))
    }
}

#[derive(Clone)]
struct PreviewRequest {
    content: PreviewContent,
    width: u16,
    height: u16,
    scroll: ScrollPosition,
}

#[derive(Clone)]
enum PreviewContent {
    Draft(DraftContent),
    Text { text: Arc<String>, raw: bool },
}

impl PreviewContent {
    fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Draft(left), Self::Draft(right)) => left.same_content(right),
            (
                Self::Text { text, raw },
                Self::Text {
                    text: other,
                    raw: other_raw,
                },
            ) => *raw == *other_raw && Arc::ptr_eq(text, other),
            _ => false,
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Draft(draft) => &draft.text,
            Self::Text { text, .. } => text,
        }
    }

    fn wrapped(&self, width: u16) -> WrappedText {
        match self {
            Self::Text { raw: true, .. } => WrappedText::raw(width),
            _ => WrappedText::new(width),
        }
    }
}

impl TextPreview {
    pub fn new() -> Self {
        let cache = RefCell::new(None::<PreviewCache>);
        let loader = Loader::start(
            "carta-text-preview",
            move |request: Option<PreviewRequest>, cancel| {
                let mut cache = cache.borrow_mut();
                let Some(request) = request else {
                    *cache = None;
                    return Ok(None);
                };
                if cache
                    .as_ref()
                    .is_none_or(|cache| !cache.content.same_content(&request.content))
                {
                    *cache = Some(PreviewCache::new(request.content, request.width));
                }
                let cache = cache.as_mut().expect("text preview cache");
                cache
                    .viewport(request.width, request.height, request.scroll, &cancel)
                    .map(Some)
            },
        );
        Self {
            loader,
            requested: None,
            visible: None,
            cache_may_exist: false,
        }
    }

    pub fn request(
        &mut self,
        draft: &DraftSession,
        width: u16,
        height: u16,
        scroll: ScrollPosition,
    ) -> Result<()> {
        let content = match self.requested.as_ref().map(|(_, request)| &request.content) {
            Some(PreviewContent::Draft(content)) if content.matches(draft) => content.clone(),
            _ => DraftContent {
                text: draft.text.clone(),
                attachments: Arc::new(draft.attachment_names().map(str::to_owned).collect()),
            },
        };
        self.request_content(PreviewContent::Draft(content), width, height, scroll)
    }

    pub fn request_text(
        &mut self,
        text: &Arc<String>,
        raw: bool,
        width: u16,
        height: u16,
        scroll: ScrollPosition,
    ) -> Result<()> {
        self.request_content(
            PreviewContent::Text {
                text: text.clone(),
                raw,
            },
            width,
            height,
            scroll,
        )
    }

    fn request_content(
        &mut self,
        content: PreviewContent,
        width: u16,
        height: u16,
        scroll: ScrollPosition,
    ) -> Result<()> {
        let same_content = self
            .requested
            .as_ref()
            .map(|(_, request)| request)
            .filter(|request| request.content.same_content(&content));
        let same_width = same_content.filter(|request| request.width == width);
        if same_width.is_some_and(|request| request.height == height && request.scroll == scroll) {
            return Ok(());
        }
        if same_width.is_none() {
            self.visible = None;
        }
        let request = PreviewRequest {
            content,
            width,
            height,
            scroll,
        };
        let ticket = self.loader.request(Some(request.clone()))?;
        self.requested = Some((ticket, request));
        self.cache_may_exist = true;
        Ok(())
    }

    pub fn cancel(&mut self) {
        if self.requested.take().is_some() {
            self.loader.cancel();
        }
        self.visible = None;
    }

    pub fn clear(&mut self) {
        self.cancel();
        if std::mem::take(&mut self.cache_may_exist) {
            let _ = self.loader.request(None);
        }
    }

    pub fn results(&self) -> Receiver<PreviewResult> {
        self.loader.results()
    }

    pub fn loaded(&mut self, result: PreviewResult) -> Result<bool> {
        let Some((ticket, request)) = self.requested.as_mut() else {
            return Ok(false);
        };
        if *ticket != result.ticket {
            return Ok(false);
        }
        let Some(viewport) = result.result? else {
            return Ok(false);
        };
        request.scroll = viewport.scroll;
        self.visible = Some(viewport);
        Ok(true)
    }

    pub fn viewport(&self) -> Option<&TextViewport> {
        self.visible.as_ref()
    }

    pub fn is_loading(&self) -> bool {
        self.requested.as_ref().is_some_and(|(_, request)| {
            self.visible.as_ref().is_none_or(|viewport| {
                (viewport.width, viewport.height, viewport.scroll)
                    != (request.width, request.height, request.scroll)
            })
        })
    }

    pub fn clamp_scroll(&self, width: u16, height: u16, scroll: ScrollPosition) -> ScrollPosition {
        self.viewport()
            .filter(|viewport| viewport.width == width && viewport.height == height)
            .and_then(|viewport| viewport.max_scroll)
            .map_or(scroll, |max| scroll.clamp(max))
    }
}

struct PreviewCache {
    content: PreviewContent,
    display_text: Option<String>,
    wrapped: WrappedText,
}

impl PreviewCache {
    fn new(content: PreviewContent, width: u16) -> Self {
        Self {
            display_text: match &content {
                PreviewContent::Draft(draft) => draft.display_text(),
                PreviewContent::Text { .. } => None,
            },
            wrapped: content.wrapped(width),
            content,
        }
    }

    fn viewport(
        &mut self,
        width: u16,
        height: u16,
        scroll: ScrollPosition,
        cancel: &Cancellation,
    ) -> Result<TextViewport> {
        if self.wrapped.width() != width {
            self.wrapped = self.content.wrapped(width);
        }
        let rows = usize::from(height);
        let wanted = match scroll {
            ScrollPosition::Start(offset) => offset.saturating_add(rows).saturating_add(1),
            ScrollPosition::End(_) => usize::MAX,
        };
        let text = self
            .display_text
            .as_deref()
            .unwrap_or_else(|| self.content.text());
        let wrapped = self
            .wrapped
            .through_while(text, wanted, || !cancel.is_cancelled());
        ensure!(!cancel.is_cancelled(), "cancelled");
        let max_scroll = (wrapped.len() < wanted).then(|| wrapped.len().saturating_sub(rows));
        let scroll = max_scroll.map_or(scroll, |max| scroll.clamp(max));
        let start = match scroll {
            ScrollPosition::Start(offset) => offset,
            ScrollPosition::End(distance) => {
                wrapped.len().saturating_sub(rows).saturating_sub(distance)
            }
        };
        Ok(TextViewport {
            scroll,
            max_scroll,
            lines: wrapped.iter().skip(start).take(rows).cloned().collect(),
            width,
            height,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::wrap_line;

    #[test]
    fn leaving_the_viewport_releases_its_worker_cache() -> Result<()> {
        let mut preview = TextPreview::new();
        let text = Arc::new("a\nb\n".to_owned());
        let retained = Arc::downgrade(&text);
        let results = preview.results();
        let receive = || -> Result<PreviewResult> {
            smol::block_on(smol::future::race(
                async { Ok(results.recv().await?) },
                async {
                    smol::Timer::after(std::time::Duration::from_secs(3)).await;
                    anyhow::bail!("viewport worker did not finish");
                },
            ))
        };
        preview.request_text(&text, false, 80, 2, ScrollPosition::End(0))?;
        assert!(preview.loaded(receive()?)?);
        drop(text);

        preview.cancel();
        assert!(retained.upgrade().is_some());
        preview.clear();
        assert!(receive()?.result?.is_none());
        assert!(retained.upgrade().is_none());
        Ok(())
    }

    #[test]
    fn end_relative_scroll_stays_anchored_across_resizes() -> Result<()> {
        let cancel = Cancellation::new();
        let content = PreviewContent::Text {
            text: Arc::new("abcdefgh\nijklmnop\nqrstuvwx".into()),
            raw: false,
        };
        let mut cache = PreviewCache::new(content, 8);
        let end = ScrollPosition::default().shift(isize::MAX);
        assert_eq!(end.shift(isize::MIN), ScrollPosition::Start(0));
        assert_eq!(cache.viewport(8, 1, end, &cancel)?.lines, ["qrstuvwx"]);

        let up = end.shift(-1);
        assert_eq!(up, ScrollPosition::End(1));
        assert_eq!(up.shift(2), end);
        let wider = cache.viewport(8, 2, up, &cancel)?;
        assert_eq!(wider.scroll, up);
        assert_eq!(wider.lines, ["abcdefgh", "ijklmnop"]);
        let narrower = cache.viewport(4, 2, up, &cancel)?;
        assert_eq!(narrower.scroll, up);
        assert_eq!(narrower.lines, ["mnop", "qrst"]);
        let clamped = cache.viewport(4, 2, end.shift(-9), &cancel)?;
        assert_eq!(clamped.scroll, ScrollPosition::End(4));
        assert_eq!(clamped.lines, ["abcd", "efgh"]);
        Ok(())
    }

    #[test]
    fn draft_rows_match_the_previous_rendering() -> Result<()> {
        let cancel = Cancellation::new();
        for text in ["", "\n", "a\n", "a\n\n", "日\t\r\n\n\u{1b}e\u{301}\u{2028}"] {
            for attachments in [
                vec![],
                vec!["report\t日本語".to_owned(), "two\u{1b}".to_owned()],
            ] {
                let mut old_text = text.to_owned();
                for (index, name) in attachments.iter().enumerate() {
                    if !old_text.ends_with('\n') {
                        old_text.push('\n');
                    }
                    old_text.push_str(&format!("Attachment {}: {}", index + 1, one_line(name)));
                }
                let content = DraftContent {
                    text: Arc::new(text.into()),
                    attachments: Arc::new(attachments),
                };
                let mut cache = PreviewCache::new(PreviewContent::Draft(content), 0);
                for width in [0, 1, 8, 40] {
                    let expected: Vec<_> = old_text
                        .split('\n')
                        .flat_map(|line| wrap_line(line, usize::from(width)))
                        .collect();
                    let height = 4;
                    for offset in [0, 1, usize::MAX, 0] {
                        let page = cache.viewport(
                            width,
                            height,
                            ScrollPosition::Start(offset),
                            &cancel,
                        )?;
                        let max = expected.len().saturating_sub(usize::from(height));
                        let start = offset.min(max);
                        assert_eq!(page.scroll, ScrollPosition::Start(start));
                        assert_eq!(
                            page.lines,
                            expected[start..]
                                .iter()
                                .take(usize::from(height))
                                .cloned()
                                .collect::<Vec<_>>()
                        );
                        if offset == usize::MAX {
                            assert_eq!(page.max_scroll, Some(max));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn preview_keeps_only_current_geometry_and_accepts_a_clamped_completion() -> Result<()> {
        let mut draft = DraftSession::new(0, "a\nb\nc\nd\n".into());
        let mut preview = TextPreview::new();
        preview.request(&draft, 80, 2, ScrollPosition::Start(usize::MAX))?;
        let first = preview.requested.as_ref().unwrap().0;
        let result = |ticket, scroll| LoadResult {
            ticket,
            complete: true,
            result: Ok(Some(TextViewport {
                scroll: ScrollPosition::Start(scroll),
                max_scroll: Some(3),
                lines: Vec::new(),
                width: 80,
                height: 2,
            })),
        };
        assert!(preview.loaded(result(first, 3))?);
        assert_eq!(
            preview.clamp_scroll(80, 2, ScrollPosition::Start(4)),
            ScrollPosition::Start(3)
        );
        assert_eq!(
            preview.clamp_scroll(80, 3, ScrollPosition::Start(4)),
            ScrollPosition::Start(4)
        );
        preview.request(&draft, 80, 2, ScrollPosition::Start(3))?;
        assert_eq!(preview.requested.as_ref().unwrap().0, first);
        preview.request(&draft, 80, 2, ScrollPosition::Start(1))?;
        let second = preview.requested.as_ref().unwrap().0;
        assert_ne!(second, first);
        assert_eq!(preview.viewport().unwrap().scroll, ScrollPosition::Start(3));
        assert!(!preview.loaded(result(first, 3))?);
        assert!(preview.loaded(result(second, 1))?);
        preview.request(&draft, 60, 2, ScrollPosition::Start(1))?;
        assert!(preview.viewport().is_none());
        let third = preview.requested.as_ref().unwrap().0;
        assert!(preview.loaded(result(third, 1))?);
        draft.restore_attachments(vec![crate::compose::OutgoingAttachment {
            name: "notes.txt".into(),
            content_type: "text/plain".into(),
            bytes: b"notes".to_vec(),
        }])?;
        preview.request(&draft, 60, 2, ScrollPosition::Start(1))?;
        assert!(preview.viewport().is_none());
        let fourth = preview.requested.as_ref().unwrap().0;
        assert!(preview.loaded(result(fourth, 1))?);
        draft.text = Arc::new(draft.text.as_ref().clone());
        preview.request(&draft, 60, 2, ScrollPosition::Start(1))?;
        assert!(preview.viewport().is_none());
        let latest = preview.requested.as_ref().unwrap().0;
        preview.clear();
        assert!(preview.viewport().is_none());
        assert!(!preview.loaded(result(latest, 1))?);
        Ok(())
    }

    #[test]
    fn changing_text_identity_or_raw_mode_invalidates_the_preview() -> Result<()> {
        let mut preview = TextPreview::new();
        let text = Arc::new("a\nb\n".to_owned());
        let start = ScrollPosition::default();
        preview.request_text(&text, false, 80, 2, start)?;
        let first = preview.requested.as_ref().unwrap().0;
        preview.request_text(&Arc::clone(&text), false, 80, 2, start)?;
        assert_eq!(preview.requested.as_ref().unwrap().0, first);

        preview.request_text(&text, true, 80, 2, start)?;
        let raw = preview.requested.as_ref().unwrap().0;
        preview.request_text(&Arc::new(text.as_ref().clone()), true, 80, 2, start)?;
        let replacement = preview.requested.as_ref().unwrap().0;
        assert_ne!(first, raw);
        assert_ne!(raw, replacement);
        for ticket in [first, raw] {
            assert!(!preview.loaded(LoadResult {
                ticket,
                result: Err(anyhow::anyhow!("stale preview")),
                complete: true,
            })?);
        }
        Ok(())
    }
}
