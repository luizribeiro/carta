use crate::compose::DraftSession;
use crate::{
    loader::{Cancellation, LoadResult, Loader},
    terminal::{WrappedText, clean_body, one_line},
};
use anyhow::{Result, ensure};
use smol::channel::Receiver;
use std::{cell::RefCell, sync::Arc};

pub struct DraftPreview {
    loader: Loader<Option<PreviewRequest>, Option<DraftViewport>>,
    requested: Option<(u64, PreviewRequest)>,
    visible: Option<DraftViewport>,
    cache_may_exist: bool,
}

pub type PreviewResult = LoadResult<Option<DraftViewport>>;

pub struct DraftViewport {
    pub scroll: usize,
    pub lines: Vec<String>,
    max_scroll: Option<usize>,
    width: u16,
    height: u16,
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
    content: DraftContent,
    width: u16,
    height: u16,
    scroll: usize,
}

impl DraftPreview {
    pub fn new() -> Self {
        let cache = RefCell::new(None::<PreviewCache>);
        let loader = Loader::start(
            "carta-draft-preview",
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
                let cache = cache.as_mut().expect("draft preview cache");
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
        scroll: usize,
    ) -> Result<()> {
        let previous = self.requested.as_ref().map(|(_, request)| request);
        let same_content = previous.filter(|request| request.content.matches(draft));
        let same_width = same_content.filter(|request| request.width == width);
        if same_width.is_some_and(|request| request.height == height && request.scroll == scroll) {
            return Ok(());
        }
        if same_width.is_none() {
            self.visible = None;
        }
        let content = same_content.map_or_else(
            || DraftContent {
                text: draft.text.clone(),
                attachments: Arc::new(draft.attachment_names().map(str::to_owned).collect()),
            },
            |request| request.content.clone(),
        );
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

    pub fn viewport(&self) -> Option<&DraftViewport> {
        self.visible.as_ref()
    }

    pub fn clamp_scroll(&self, width: u16, height: u16, scroll: usize) -> usize {
        self.viewport()
            .filter(|viewport| viewport.width == width && viewport.height == height)
            .and_then(|viewport| viewport.max_scroll)
            .map_or(scroll, |max| scroll.min(max))
    }
}

struct PreviewCache {
    content: DraftContent,
    display_text: Option<String>,
    wrapped: WrappedText,
}

impl PreviewCache {
    fn new(content: DraftContent, width: u16) -> Self {
        Self {
            display_text: content.display_text(),
            content,
            wrapped: WrappedText::new(width),
        }
    }

    fn viewport(
        &mut self,
        width: u16,
        height: u16,
        scroll: usize,
        cancel: &Cancellation,
    ) -> Result<DraftViewport> {
        if self.wrapped.width() != width {
            self.wrapped = WrappedText::new(width);
        }
        let rows = usize::from(height);
        let wanted = scroll.saturating_add(rows).saturating_add(1);
        let text = self.display_text.as_deref().unwrap_or(&self.content.text);
        let wrapped = self
            .wrapped
            .through_while(text, wanted, || !cancel.is_cancelled());
        ensure!(!cancel.is_cancelled(), "cancelled");
        let max_scroll = (wrapped.len() < wanted).then(|| wrapped.len().saturating_sub(rows));
        let scroll = max_scroll.map_or(scroll, |max| scroll.min(max));
        Ok(DraftViewport {
            scroll,
            max_scroll,
            lines: wrapped.iter().skip(scroll).take(rows).cloned().collect(),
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
        let mut preview = DraftPreview::new();
        let draft = DraftSession::new(0, "a\nb\n".to_owned());
        let retained = Arc::downgrade(&draft.text);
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
        preview.request(&draft, 80, 2, 0)?;
        assert!(preview.loaded(receive()?)?);
        drop(draft);

        preview.cancel();
        assert!(retained.upgrade().is_some());
        preview.clear();
        assert!(receive()?.result?.is_none());
        assert!(retained.upgrade().is_none());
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
                let mut cache = PreviewCache::new(content, 0);
                for width in [0, 1, 8, 40] {
                    let expected: Vec<_> = old_text
                        .split('\n')
                        .flat_map(|line| wrap_line(line, usize::from(width)))
                        .collect();
                    let height = 4;
                    for offset in [0, 1, usize::MAX, 0] {
                        let page = cache.viewport(width, height, offset, &cancel)?;
                        let max = expected.len().saturating_sub(usize::from(height));
                        let start = offset.min(max);
                        assert_eq!(page.scroll, start);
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
        let mut preview = DraftPreview::new();
        preview.request(&draft, 80, 2, usize::MAX)?;
        let first = preview.requested.as_ref().unwrap().0;
        let result = |ticket, scroll| LoadResult {
            ticket,
            complete: true,
            result: Ok(Some(DraftViewport {
                scroll,
                max_scroll: Some(3),
                lines: Vec::new(),
                width: 80,
                height: 2,
            })),
        };
        assert!(preview.loaded(result(first, 3))?);
        assert_eq!(preview.clamp_scroll(80, 2, 4), 3);
        assert_eq!(preview.clamp_scroll(80, 3, 4), 4);
        preview.request(&draft, 80, 2, 3)?;
        assert_eq!(preview.requested.as_ref().unwrap().0, first);
        preview.request(&draft, 80, 2, 1)?;
        let second = preview.requested.as_ref().unwrap().0;
        assert_ne!(second, first);
        assert_eq!(preview.viewport().unwrap().scroll, 3);
        assert!(!preview.loaded(result(first, 3))?);
        assert!(preview.loaded(result(second, 1))?);
        preview.request(&draft, 60, 2, 1)?;
        assert!(preview.viewport().is_none());
        let third = preview.requested.as_ref().unwrap().0;
        assert!(preview.loaded(result(third, 1))?);
        draft.restore_attachments(vec![crate::compose::OutgoingAttachment {
            name: "notes.txt".into(),
            content_type: "text/plain".into(),
            bytes: b"notes".to_vec(),
        }])?;
        preview.request(&draft, 60, 2, 1)?;
        assert!(preview.viewport().is_none());
        let fourth = preview.requested.as_ref().unwrap().0;
        assert!(preview.loaded(result(fourth, 1))?);
        draft.text = Arc::new(draft.text.as_ref().clone());
        preview.request(&draft, 60, 2, 1)?;
        assert!(preview.viewport().is_none());
        let latest = preview.requested.as_ref().unwrap().0;
        preview.clear();
        assert!(preview.viewport().is_none());
        assert!(!preview.loaded(result(latest, 1))?);
        Ok(())
    }
}
