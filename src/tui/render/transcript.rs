use super::RenderSnapshot;
mod markdown;
use crate::source_link::ScreenLink;
use crate::terminal_text::terminal_text;
use crate::tool_output::{
    BACKGROUND_VERIFICATION_LABEL, WEB_FETCH_ACTIVITY_LABEL, WEB_READ_ACTIVITY_LABEL,
    operation_label, tool_subject,
};
use crate::tui::{chinese_ui, style, ui_text};

use crate::{
    InputAttachmentView, ProductView, ProductViewContent, ProductViewItem, ProviderDiagnosticView,
    ProviderUsageView, ReviewStateView, ToolView, ToolViewState, UsageFinalityView,
};
use codepursuit_protocol::{ModelAttemptId, ProviderLiveSignal, TurnId};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Wrap};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct TranscriptCache {
    session_id: String,
    cursor: u64,
    blocks: Vec<TranscriptBlock>,
    last_scroll_back: usize,
    viewport_top: usize,
    last_width: Option<u16>,
    reading_anchor: Option<ReadingAnchor>,
    visible_links: Vec<ScreenLink>,
    visible_expandables: Vec<super::ExpandableHit>,
    activity_layout: Option<ActivityLayout>,
    live_layout: Option<LiveLayout>,
}

enum ReadingAnchor {
    Block {
        block_id: u64,
        updated_at: u64,
        position: ReadingPosition,
    },
    Live {
        attempt_id: ModelAttemptId,
        position: ReadingPosition,
    },
}

enum ReadingPosition {
    Source {
        position: markdown::SourcePosition,
        row_bias: usize,
        previous_row: usize,
    },
    Row(usize),
    AfterBlock,
}

impl ReadingPosition {
    fn capture(layout: &BlockLayout, row: usize) -> Self {
        if row >= layout.height {
            return Self::AfterBlock;
        }
        let line = layout.line_offsets.partition_point(|offset| *offset <= row) - 1;
        match layout
            .source_offsets
            .as_ref()
            .and_then(|sources| sources[line])
        {
            Some(position) => Self::Source {
                position,
                row_bias: row - layout.line_offsets[line],
                previous_row: row,
            },
            None => Self::Row(row),
        }
    }

    fn resolve(&self, layout: &BlockLayout, unchanged: bool) -> usize {
        match *self {
            Self::AfterBlock => layout.height,
            Self::Row(row) => row.min(layout.height.saturating_sub(1)),
            Self::Source {
                position,
                row_bias,
                previous_row,
            } => {
                let line = unchanged.then_some(()).and_then(|()| {
                    layout.source_offsets.as_ref()?.iter().enumerate().fold(
                        None,
                        |best: Option<(usize, markdown::SourcePosition)>, (line, source)| {
                            let Some(source) = *source else {
                                return best;
                            };
                            if source <= position && best.is_none_or(|(_, old)| source > old) {
                                Some((line, source))
                            } else {
                                best
                            }
                        },
                    )
                });
                match line {
                    Some((line, _)) => {
                        let start = layout.line_offsets[line];
                        let height = layout.line_offsets[line + 1] - start;
                        start + row_bias.min(height.saturating_sub(1))
                    }
                    None => previous_row.min(layout.height.saturating_sub(1)),
                }
            }
        }
    }
}

struct ActivityLayout {
    width: u16,
    expanded: bool,
    expanded_ids: std::collections::HashSet<u64>,
    groups: Vec<(std::ops::Range<usize>, Option<BlockLayout>, u64, bool)>,
}

struct LiveLayout {
    signal: Arc<ProviderLiveSignal>,
    width: u16,
    presentation: LivePresentation,
    layout: Option<BlockLayout>,
    body_range: std::ops::Range<usize>,
    body_without_layout: Option<Vec<markdown::LinkedLine>>,
    highlights: markdown::CodeHighlights,
}

impl LiveLayout {
    fn into_body(self) -> Option<Vec<markdown::LinkedLine>> {
        self.body_without_layout.or_else(|| {
            self.layout.map(|layout| {
                layout
                    .lines
                    .into_iter()
                    .zip(
                        layout
                            .source_offsets
                            .expect("live layouts include source offsets"),
                    )
                    .skip(self.body_range.start)
                    .take(self.body_range.len())
                    .map(|(line, source)| markdown::LinkedLine {
                        line,
                        source,
                        ..Default::default()
                    })
                    .collect()
            })
        })
    }
}

impl TranscriptCache {
    pub(super) fn sync(&mut self, view: &ProductView) {
        if self.session_id != view.session_id.as_str() {
            self.session_id = view.session_id.as_str().to_owned();
            self.cursor = view.cursor.0;
            self.blocks = view.items.iter().enumerate().map(project_block).collect();
            self.last_scroll_back = 0;
            self.viewport_top = 0;
            self.last_width = None;
            self.reading_anchor = None;
            self.visible_expandables.clear();
            self.activity_layout = None;
            self.live_layout = None;
            return;
        }

        if self.cursor == view.cursor.0 && self.blocks.len() == view.items.len() {
            return;
        }
        if let Some(layout) = &mut self.activity_layout {
            // A zero-width layout is never rendered. Keep its last display mode
            // until render can detect a toggle that arrived with these items.
            layout.width = 0;
            layout.groups.clear();
        }
        for (index, block) in self.blocks.iter_mut().enumerate() {
            let item = &view.items[index];
            let state_changed = match (&block.content, &item.content) {
                (TranscriptBlockContent::Tool { state, .. }, ProductViewContent::Tool(tool)) => {
                    *state != tool.state
                }
                _ => false,
            };
            if block.updated_at != item.updated_at || state_changed {
                *block = project_block((index, item));
            }
        }
        self.blocks.extend(
            view.items
                .iter()
                .enumerate()
                .skip(self.blocks.len())
                .map(project_block),
        );
        self.cursor = view.cursor.0;
    }

    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, snapshot: &RenderSnapshot) {
        self.visible_links.clear();
        self.visible_expandables.clear();
        if snapshot.live.is_none() || area.width == 0 || area.height == 0 {
            self.live_layout = None;
        }
        if area.width == 0 || area.height == 0 {
            return;
        }
        if self.blocks.is_empty() && snapshot.live.is_none() && snapshot.provider_activity.is_none()
        {
            let paragraph = Paragraph::new(Text::from(welcome_lines())).wrap(Wrap { trim: false });
            frame.render_widget(paragraph, area);
            return;
        }

        for block in &mut self.blocks {
            ensure_block_layout(block, snapshot, area.width);
        }

        let has_content = !self.blocks.is_empty();
        let activity_reflow = self.activity_layout.as_ref().is_some_and(|layout| {
            layout.expanded != snapshot.expanded_activity
                && layout.expanded_ids == snapshot.expanded_ids
                && self.last_scroll_back == snapshot.scroll_back
        });
        if self.activity_layout.as_ref().is_none_or(|layout| {
            layout.width != area.width
                || layout.expanded != snapshot.expanded_activity
                || layout.expanded_ids != snapshot.expanded_ids
        }) {
            self.activity_layout = Some(ActivityLayout {
                width: area.width,
                expanded: snapshot.expanded_activity,
                expanded_ids: snapshot.expanded_ids.clone(),
                groups: activity_groups_for_render(
                    &self.blocks,
                    snapshot.expanded_activity,
                    &snapshot.expanded_ids,
                )
                .into_iter()
                .map(|(group, id, hit_header)| {
                    let folded = (!snapshot.expanded_activity
                        && !snapshot.expanded_ids.contains(&id)
                        && foldable_group(&self.blocks[group.clone()]))
                    .then(|| folded_activity_layout(&self.blocks[group.clone()], area.width));
                    (group, folded, id, hit_header)
                })
                .collect(),
            });
        }
        let layouts: Vec<_> = self
            .activity_layout
            .as_ref()
            .expect("activity layout is prepared")
            .groups
            .iter()
            .map(|(group, folded, _, _)| {
                folded.as_ref().unwrap_or_else(|| {
                    self.blocks[group.start]
                        .layout
                        .as_ref()
                        .expect("a transcript block has a layout before rendering")
                })
            })
            .collect();
        let mut block_starts = Vec::with_capacity(layouts.len());
        let mut total_height = 0;
        let width_changed = self.last_width.is_some_and(|width| width != area.width);
        let reflow_anchor = ((width_changed || activity_reflow)
            && self.last_scroll_back != 0
            && snapshot.scroll_back != 0)
            .then_some(self.reading_anchor.as_ref())
            .flatten();
        let mut reflowed_top = None;
        for (index, layout) in layouts.iter().enumerate() {
            if index > 0 {
                total_height += 1;
            }
            block_starts.push(total_height);
            if let Some(ReadingAnchor::Block {
                block_id,
                updated_at,
                position,
            }) = reflow_anchor
            {
                let group = &self
                    .activity_layout
                    .as_ref()
                    .expect("activity layout is prepared")
                    .groups[index]
                    .0;
                let block = &self.blocks[group.start];
                if block.id == *block_id
                    && (width_changed
                        || (block.updated_at == *updated_at
                            && matches!(block.content, TranscriptBlockContent::Assistant { .. })))
                {
                    reflowed_top = Some(
                        total_height + position.resolve(layout, block.updated_at == *updated_at),
                    );
                }
            }
            total_height += layout.height;
        }

        let activity_layout = if snapshot.live.is_none() {
            snapshot.provider_activity.as_ref().and_then(|activity| {
                let stopped = !super::turn_active(snapshot);
                let lines = if stopped && saved_observation(snapshot, &activity.attempt_id) {
                    vec![Line::styled(
                        ui_text(
                            "  ◇ Unfinished output observation saved · /partial",
                            "  ◇ 已保存未完成的输出 · /partial",
                        ),
                        style::warning(),
                    )]
                } else {
                    provider_activity_lines(
                        stopped,
                        current_attempt_rejected(snapshot, &activity.attempt_id),
                    )
                };
                (!lines.is_empty()).then(|| layout_lines(lines, area.width, true))
            })
        } else {
            None
        };
        let live_reflow = match (
            reflow_anchor.filter(|_| width_changed),
            self.live_layout.as_ref(),
            snapshot.live.as_ref(),
        ) {
            (
                Some(ReadingAnchor::Live {
                    attempt_id,
                    position,
                }),
                Some(cached),
                Some(live),
            ) if cached.presentation == LivePresentation::Active
                && LivePresentation::for_snapshot(live, snapshot) == LivePresentation::Active
                && cached.signal.attempt_id == *attempt_id
                && live.attempt_id == *attempt_id
                && live
                    .assistant_text
                    .starts_with(&cached.signal.assistant_text) =>
            {
                Some(position)
            }
            _ => None,
        };
        let live_layout = if let Some(live) = snapshot.live.as_ref() {
            let presentation = LivePresentation::for_snapshot(live, snapshot);
            if self.live_layout.as_ref().is_none_or(|cached| {
                !Arc::ptr_eq(&cached.signal, live)
                    || cached.width != area.width
                    || cached.presentation != presentation
            }) {
                let (body, mut highlights, same_text) = match self.live_layout.take() {
                    Some(mut cached) if cached.signal.attempt_id == live.attempt_id => {
                        let highlights = std::mem::take(&mut cached.highlights);
                        let same_text = cached.signal.assistant_text == live.assistant_text;
                        let body = (cached.width == area.width && same_text)
                            .then(|| cached.into_body())
                            .flatten();
                        (body, highlights, same_text)
                    }
                    _ => (None, markdown::CodeHighlights::default(), false),
                };
                let (layout, body_range, body_without_layout) =
                    if presentation == LivePresentation::Compaction {
                        if !same_text {
                            highlights = markdown::CodeHighlights::default();
                        }
                        (None, 0..0, body)
                    } else {
                        let (rows, body_range) =
                            live_lines(live, presentation, area.width, body, &mut highlights);
                        let layout = (!rows.is_empty()).then(|| {
                            let (lines, sources) =
                                rows.into_iter().map(|row| (row.line, row.source)).unzip();
                            let mut layout = layout_lines(lines, area.width, true);
                            layout.source_offsets = Some(sources);
                            layout
                        });
                        let body_without_layout =
                            (layout.is_none() && !live.assistant_text.is_empty()).then(Vec::new);
                        (layout, body_range, body_without_layout)
                    };
                self.live_layout = Some(LiveLayout {
                    signal: Arc::clone(live),
                    width: area.width,
                    presentation,
                    layout,
                    body_range,
                    body_without_layout,
                    highlights,
                });
            }
            self.live_layout
                .as_ref()
                .and_then(|cached| cached.layout.as_ref())
        } else {
            activity_layout.as_ref()
        };
        let live_start = total_height + usize::from(live_layout.is_some() && has_content);
        if let Some(layout) = live_layout {
            if let Some(position) = live_reflow {
                reflowed_top = Some(live_start + position.resolve(layout, true));
            }
            total_height = live_start + layout.height;
        }

        let viewport_height = area.height as usize;
        let bottom = total_height.saturating_sub(viewport_height);
        self.viewport_top = adjusted_viewport_top(
            reflowed_top.unwrap_or(self.viewport_top),
            self.last_scroll_back,
            snapshot.scroll_back,
            bottom,
        );
        self.last_scroll_back = snapshot.scroll_back;
        self.last_width = Some(area.width);
        self.reading_anchor = if snapshot.scroll_back == 0 {
            None
        } else {
            let group = block_starts.partition_point(|start| *start <= self.viewport_top);
            let block_anchor = group.checked_sub(1).and_then(|index| {
                let row = self.viewport_top - block_starts[index];
                let layout = layouts[index];
                (row <= layout.height).then(|| {
                    let group = &self
                        .activity_layout
                        .as_ref()
                        .expect("activity layout is prepared")
                        .groups[index]
                        .0;
                    let block = &self.blocks[group.start];
                    ReadingAnchor::Block {
                        block_id: block.id,
                        updated_at: block.updated_at,
                        position: ReadingPosition::capture(layout, row),
                    }
                })
            });
            block_anchor.or_else(|| {
                let cached = self.live_layout.as_ref()?;
                let layout = cached.layout.as_ref()?;
                let row = self.viewport_top.checked_sub(live_start)?;
                if cached.presentation != LivePresentation::Active || row >= layout.height {
                    return None;
                }
                let line = layout.line_offsets.partition_point(|offset| *offset <= row) - 1;
                cached
                    .body_range
                    .contains(&line)
                    .then(|| ReadingAnchor::Live {
                        attempt_id: cached.signal.attempt_id.clone(),
                        position: ReadingPosition::capture(layout, row),
                    })
            })
        };
        let viewport_end = self
            .viewport_top
            .saturating_add(viewport_height)
            .min(total_height);

        for ((layout, start), (group, _folded, _id, hit_header)) in
            layouts.into_iter().zip(block_starts).zip(
                self.activity_layout
                    .as_ref()
                    .expect("activity layout is prepared")
                    .groups
                    .iter(),
            )
        {
            render_layout_segment(frame, area, start, self.viewport_top, viewport_end, layout);
            let detail_row = matches!(
                self.blocks[group.start].content,
                TranscriptBlockContent::Context { .. }
                    | TranscriptBlockContent::Review { .. }
                    | TranscriptBlockContent::LocalShell { .. }
            );
            if detail_row || *hit_header {
                let row_start = start;
                // Context, review, and local-shell rows use their title as the disclosure
                // control. Their body remains available for ordinary text
                // selection and source-link clicks after expansion.
                let row_end = if detail_row {
                    start.saturating_add(1)
                } else {
                    start.saturating_add(layout.height)
                };
                let visible_start = row_start.max(self.viewport_top);
                let visible_end = row_end.min(viewport_end);
                if visible_start < visible_end {
                    self.visible_expandables.push(super::ExpandableHit {
                        area: Rect::new(
                            area.x,
                            area.y + (visible_start - self.viewport_top) as u16,
                            area.width,
                            (visible_end - visible_start) as u16,
                        ),
                        id: self.blocks[group.start].id,
                    });
                }
            }
            for (line, link) in &layout.links {
                let row = start + layout.line_offsets[*line];
                // Tiny terminals can rewrap a prefix wider than the entire viewport.
                if !(self.viewport_top..viewport_end).contains(&row)
                    || layout.line_offsets[*line + 1] != layout.line_offsets[*line] + 1
                {
                    continue;
                }
                let left = link.columns.start.min(area.width as usize) as u16;
                let right = link.columns.end.min(area.width as usize) as u16;
                if right > left {
                    self.visible_links.push(ScreenLink {
                        area: Rect::new(
                            area.x + left,
                            area.y + (row - self.viewport_top) as u16,
                            right - left,
                            1,
                        ),
                        target: std::sync::Arc::clone(&link.target),
                    });
                }
            }
        }

        if let Some(layout) = live_layout {
            render_layout_segment(
                frame,
                area,
                live_start,
                self.viewport_top,
                viewport_end,
                layout,
            );
        }
    }

    pub(super) fn visible_links(&self) -> &[ScreenLink] {
        &self.visible_links
    }

    pub(super) fn render_focus(&self, frame: &mut Frame<'_>, focus: Option<u64>) {
        for hit in self
            .visible_expandables
            .iter()
            .filter(|hit| Some(hit.id) == focus)
        {
            let area = Rect::new(hit.area.x, hit.area.y, hit.area.width, 1);
            frame.buffer_mut().set_style(area, style::selected());
        }
    }

    pub(super) fn expandable_hits(&self) -> &[super::ExpandableHit] {
        &self.visible_expandables
    }
}

fn activity_groups(blocks: &[TranscriptBlock], expanded: bool) -> Vec<std::ops::Range<usize>> {
    let mut groups = Vec::new();
    let mut start = 0;
    while start < blocks.len() {
        if !expanded {
            let tool_end = settled_tool_activity_end(blocks, start);
            if tool_end > start {
                groups.push(start..tool_end);
                start = tool_end;
                continue;
            }
        }

        groups.push(start..start + 1);
        start += 1;
    }
    groups
}

fn activity_groups_for_render(
    blocks: &[TranscriptBlock],
    expanded: bool,
    expanded_ids: &std::collections::HashSet<u64>,
) -> Vec<(std::ops::Range<usize>, u64, bool)> {
    if expanded {
        return activity_groups(blocks, true)
            .into_iter()
            .map(|group| (group.clone(), blocks[group.start].id, false))
            .collect();
    }
    let mut groups = Vec::new();
    for group in activity_groups(blocks, false) {
        let id = blocks[group.start].id;
        if expanded_ids.contains(&id) {
            groups.extend(
                (group.start..group.end).map(|index| (index..index + 1, id, index == group.start)),
            );
        } else {
            groups.push((group.clone(), id, foldable_group(&blocks[group])));
        }
    }
    groups
}

fn foldable_group(blocks: &[TranscriptBlock]) -> bool {
    blocks.len() > 1 || blocks.iter().all(settled_tool)
}

fn settled_tool_activity_end(blocks: &[TranscriptBlock], start: usize) -> usize {
    let Some(turn_id) = blocks[start].activity.as_ref() else {
        return start + 1;
    };
    let Some(state) = tool_state(&blocks[start]) else {
        return start + 1;
    };
    if !settled_tool_for_turn(&blocks[start], turn_id) {
        return start + 1;
    }
    // Keep check results, historical globs, background task IDs and web
    // results visible even when adjacent successful tools are folded.
    if folds_individually(&blocks[start]) {
        return start + 1;
    }
    let plan = blocks[start].plan_summary.is_some();

    let mut end = start + 1;
    while end < blocks.len()
        && settled_tool_for_turn(&blocks[end], turn_id)
        && !folds_individually(&blocks[end])
        && tool_state(&blocks[end]) == Some(state)
        && blocks[end].plan_summary.is_some() == plan
    {
        end += 1;
    }
    end
}

fn folds_individually(block: &TranscriptBlock) -> bool {
    matches!(
        &block.content,
        TranscriptBlockContent::Tool { operation, verification, .. }
            if (operation == "Verify" && verification.is_some()) || matches!(
                operation.as_str(),
                crate::tool_output::GIT_GLOB_ACTIVITY_LABEL
                    | "Goal report"
                    | BACKGROUND_VERIFICATION_LABEL
                    | WEB_FETCH_ACTIVITY_LABEL
                    | WEB_READ_ACTIVITY_LABEL
                    | "Research status"
                    | "Wait for research"
                    | "Stop research"
                    | "Coding status"
                    | "Wait for coding task"
                    | "Guide coding task"
                    | "Stop coding task"
            )
    )
}

fn tool_state(block: &TranscriptBlock) -> Option<ToolViewState> {
    match &block.content {
        TranscriptBlockContent::Tool { state, .. } => Some(*state),
        _ => None,
    }
}

fn is_failed_tool(block: &TranscriptBlock) -> bool {
    matches!(
        &block.content,
        TranscriptBlockContent::Tool {
            state: ToolViewState::Failed
                | ToolViewState::TimedOut
                | ToolViewState::Cancelled
                | ToolViewState::Denied
                | ToolViewState::Interrupted,
            ..
        }
    )
}

fn settled_tool(block: &TranscriptBlock) -> bool {
    matches!(
        &block.content,
        TranscriptBlockContent::Tool {
            state: ToolViewState::Succeeded
                | ToolViewState::Failed
                | ToolViewState::TimedOut
                | ToolViewState::Cancelled
                | ToolViewState::Denied
                | ToolViewState::Interrupted,
            ..
        }
    )
}

fn settled_tool_for_turn(block: &TranscriptBlock, turn_id: &TurnId) -> bool {
    settled_tool(block)
        && block
            .activity
            .as_ref()
            .is_some_and(|activity_turn_id| activity_turn_id == turn_id)
}

fn folded_activity_layout(blocks: &[TranscriptBlock], width: u16) -> BlockLayout {
    let state = tool_state(blocks.first().expect("a folded group contains a Tool"))
        .expect("a folded group contains only Tools");
    let failed = blocks.first().is_some_and(is_failed_tool);
    let is_plan = blocks.iter().all(|block| block.plan_summary.is_some());
    let mut check_result = false;
    let mut summary = if is_plan {
        blocks
            .iter()
            .rev()
            .find_map(|block| block.plan_summary.clone())
            .expect("a plan group retains its current summary")
    } else if blocks.len() == 1 {
        let TranscriptBlockContent::Tool {
            operation,
            subject,
            verification,
            ..
        } = &blocks[0].content
        else {
            unreachable!("a folded group contains only Tools");
        };
        let action = match verification {
            Some((conclusion, exit))
                if operation == "Verify"
                    && (!failed || (state == ToolViewState::Failed && conclusion == "failed")) =>
            {
                check_result = true;
                format!("{conclusion} · exit {exit} ·")
            }
            _ => activity_operation_phrase(operation, state == ToolViewState::Succeeded, false),
        };
        let subject = subject.replace(['\n', '\t'], " ");
        if subject.is_empty() {
            action
        } else {
            format!("{action} {subject}")
        }
    } else {
        let mut operations = Vec::new();
        for block in blocks {
            let TranscriptBlockContent::Tool { operation, .. } = &block.content else {
                unreachable!("a folded group contains only Tools");
            };
            if !operations.contains(operation) {
                operations.push(operation.clone());
            }
        }
        natural_join_activity(
            operations
                .iter()
                .map(|operation| {
                    activity_operation_phrase(operation, state == ToolViewState::Succeeded, true)
                })
                .collect(),
        )
    };
    if failed && !check_result {
        summary = format!("{} · {summary}", tool_state_label(state));
    }

    let prefix = "  ▸ ";
    let marker = if failed { "✗ " } else { "" };
    let available = (width as usize)
        .saturating_sub(UnicodeWidthStr::width(prefix))
        .saturating_sub(UnicodeWidthStr::width(marker));
    if !is_plan {
        summary = super::changes::shorten(&summary, available);
    }
    let mut spans = vec![Span::styled(prefix, style::muted())];
    if failed {
        spans.push(Span::styled(marker, style::error()));
    }
    spans.push(Span::styled(
        summary,
        if failed || check_result {
            style::warning()
        } else if is_plan {
            style::emphasis()
        } else {
            style::muted()
        },
    ));
    let mut lines = vec![Line::from(spans)];

    if let Some(notes) = blocks
        .iter()
        .rev()
        .find_map(|block| (!block.notes.is_empty()).then_some(block.notes.as_slice()))
    {
        let note_style = if failed {
            style::body()
        } else {
            style::warning()
        };
        for note in notes {
            let note = super::changes::shorten(note, (width as usize).saturating_sub(4));
            lines.push(Line::from(Span::styled(format!("    {note}"), note_style)));
        }
    }

    layout_lines(lines, width, false)
}

// These are fixed operation_label values. Keep the originals for grouping and
// translate only the visible label, never a tool name, argument or path.
pub(super) fn operation_text(label: &str) -> &str {
    if !chinese_ui() {
        return label;
    }
    match label {
        "Read" => "读取",
        "Edit" => "编辑",
        "Move" => "移动",
        "Delete" => "删除",
        "Run" => "运行",
        "Verify" => "验证",
        BACKGROUND_VERIFICATION_LABEL => "启动后台验证",
        "Search" => "搜索",
        "Glob" => "匹配路径",
        "List" => "列出目录",
        "Git status" => "Git 状态",
        "Diff" => "查看差异",
        "Definition" => "查找定义",
        "References" => "查找引用",
        "Diagnostics" => "查看诊断",
        "Check" => "检查",
        "Research" => "研究",
        "Rewind" => "回退",
        "Question" => "提问",
        "Plan" => "计划",
        "Read output" => "读取进程输出",
        "Tool" => "工具调用",
        _ => label,
    }
}

fn activity_operation_phrase(operation: &str, succeeded: bool, multiple: bool) -> String {
    if chinese_ui() {
        let action = operation_text(operation);
        return if succeeded {
            format!("已完成 · {action}")
        } else {
            action.to_owned()
        };
    }
    if !multiple {
        if !succeeded {
            return operation.to_owned();
        }
        return match operation {
            "Edit" => "Edited".to_owned(),
            "Run" => "Ran".to_owned(),
            "Verify" => "Ran check".to_owned(),
            BACKGROUND_VERIFICATION_LABEL => "Started verification".to_owned(),
            "Search" => "Searched".to_owned(),
            "List" => "Listed".to_owned(),
            "Git status" => "Checked Git status".to_owned(),
            "Diff" => "Viewed diff".to_owned(),
            "Definition" => "Looked up definition".to_owned(),
            "References" => "Looked up references".to_owned(),
            "Diagnostics" => "Checked diagnostics".to_owned(),
            "Check" => "Ran check".to_owned(),
            "Research" => "Researched".to_owned(),
            "Rewind" => "Rewound".to_owned(),
            "Question" => "Asked a question".to_owned(),
            _ => operation.to_owned(),
        };
    }

    match (operation, succeeded) {
        ("Read", _) => "read files".to_owned(),
        ("Edit", true) => "edited files".to_owned(),
        ("Edit", false) => "edit files".to_owned(),
        ("Run", true) => "ran commands".to_owned(),
        ("Run", false) => "run commands".to_owned(),
        ("Verify", true) => "ran verification".to_owned(),
        ("Verify", false) => "verify results".to_owned(),
        ("Search" | "Glob", true) => "searched files".to_owned(),
        ("Search" | "Glob", false) => "search files".to_owned(),
        ("List", true) => "listed directories".to_owned(),
        ("List", false) => "list directories".to_owned(),
        ("Git status", true) => "checked Git status".to_owned(),
        ("Git status", false) => "Git status".to_owned(),
        ("Diff", true) => "viewed diffs".to_owned(),
        ("Diff", false) => "Diffs".to_owned(),
        ("Definition", true) => "looked up definitions".to_owned(),
        ("Definition", false) => "Definitions".to_owned(),
        ("References", true) => "looked up references".to_owned(),
        ("References", false) => "References".to_owned(),
        ("Diagnostics", true) => "checked diagnostics".to_owned(),
        ("Diagnostics", false) => "Diagnostics".to_owned(),
        ("Check", true) => "ran checks".to_owned(),
        ("Check", false) => "Run checks".to_owned(),
        ("Research", true) => "researched tasks".to_owned(),
        ("Research", false) => "Research tasks".to_owned(),
        ("Rewind", true) => "rewound files".to_owned(),
        ("Rewind", false) => "Rewind files".to_owned(),
        ("Read output", _) => "read process output".to_owned(),
        ("Question", _) => "asked questions".to_owned(),
        ("Tool", true) => "used tools".to_owned(),
        ("Tool", false) => "Tool calls".to_owned(),
        (other, _) => other.to_owned(),
    }
}

fn natural_join_activity(actions: Vec<String>) -> String {
    if chinese_ui() {
        return actions.join("、");
    }
    let actions = actions
        .into_iter()
        .enumerate()
        .map(|(index, action)| {
            if index == 0 {
                uppercase_first(&action)
            } else {
                lowercase_first(&action)
            }
        })
        .collect::<Vec<_>>();
    match actions.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, [first])) => format!("{first} and {last}"),
        Some((last, preceding)) => format!("{}, and {last}", preceding.join(", ")),
    }
}

fn uppercase_first(value: &str) -> String {
    let mut chars = value.chars();
    chars.next().map_or_else(String::new, |first| {
        format!("{}{}", first.to_uppercase(), chars.as_str())
    })
}

fn lowercase_first(value: &str) -> String {
    let mut chars = value.chars();
    chars.next().map_or_else(String::new, |first| {
        format!("{}{}", first.to_lowercase(), chars.as_str())
    })
}

fn tool_failure_reasons(tool: &ToolView) -> Vec<String> {
    if !matches!(
        tool.state,
        ToolViewState::Failed
            | ToolViewState::TimedOut
            | ToolViewState::Cancelled
            | ToolViewState::Denied
            | ToolViewState::Interrupted
    ) {
        return Vec::new();
    }
    let preview = crate::tool_output::preview(tool);
    let stderr = preview
        .iter()
        .filter(|line| {
            line.strip_prefix("stderr:")
                .is_some_and(|diagnostic| !diagnostic.trim().is_empty())
        })
        .cloned()
        .collect::<Vec<_>>();
    if let Some(first) = stderr.first() {
        let mut reasons = vec![first.clone()];
        if stderr.last().is_some_and(|last| last != first) {
            reasons.push(
                stderr
                    .last()
                    .expect("stderr preview has a last line")
                    .clone(),
            );
        }
        return reasons;
    }
    preview
        .iter()
        .find(|line| {
            line.contains("error:") || line.contains("warning:") || line.contains("failed")
        })
        .or_else(|| {
            preview
                .iter()
                .find(|line| !line.starts_with("exit ") && !line.starts_with("stdout:"))
        })
        .cloned()
        .or_else(|| preview.first().cloned())
        .or_else(|| Some(tool_state_label(tool.state).to_owned()))
        .into_iter()
        .collect()
}

fn tool_notes(tool: &ToolView) -> Vec<String> {
    let mut notes = if crate::tool_output::is_background_verification(tool)
        || crate::tool_output::is_web(tool)
        || (tool.state == ToolViewState::Succeeded
            && (tool.operation == codepursuit_core::GOAL_REPORT_OPERATION
                || crate::tool_output::is_workspace_search(tool)
                || crate::tool_output::is_git_glob(tool)))
    {
        crate::tool_output::preview(tool)
    } else {
        tool_failure_reasons(tool)
    };
    if let Some(rule_id) = tool
        .approval
        .as_ref()
        .and_then(|approval| approval.permission_rule_id.as_deref())
    {
        notes.push(format!(
            "{} {}",
            ui_text(
                "Allowed by exact-call permission rule",
                "由精确调用规则允许"
            ),
            terminal_text(rule_id)
        ));
    }
    if let Some(note) = tool
        .approval
        .as_ref()
        .and_then(|approval| approval.rejection_note.as_deref())
    {
        let note = terminal_text(note).replace(['\n', '\t'], " ");
        let note = super::changes::shorten(&note, 200);
        notes.push(format!("{} {note}", ui_text("Denial note:", "拒绝理由")));
    }
    notes
}

fn task_plan_summary_text(tool: &ToolView) -> String {
    task_plan_summary_line(tool, u16::MAX)
        .map(|line| line.to_string().trim().to_owned())
        .unwrap_or_else(|| ui_text("Plan details unavailable", "无法读取计划详情").to_owned())
}

fn adjusted_viewport_top(
    current_top: usize,
    last_scroll_back: usize,
    scroll_back: usize,
    bottom: usize,
) -> usize {
    let top = if scroll_back == 0 {
        bottom
    } else if last_scroll_back == 0 {
        bottom.saturating_sub(scroll_back)
    } else if scroll_back > last_scroll_back {
        current_top.saturating_sub(scroll_back - last_scroll_back)
    } else {
        current_top.saturating_add(last_scroll_back - scroll_back)
    };
    top.min(bottom)
}

struct TranscriptBlock {
    id: u64,
    updated_at: u64,
    activity: Option<TurnId>,
    notes: Vec<String>,
    plan_summary: Option<String>,
    content: TranscriptBlockContent,
    layout: Option<BlockLayout>,
}

enum TranscriptBlockContent {
    User {
        text: String,
        attachments: Vec<InputAttachmentView>,
    },
    Assistant {
        text: String,
    },
    ProviderObservation {
        attempt: String,
        items: usize,
        omitted_items: usize,
        omitted_bytes: usize,
    },
    Tool {
        item_index: usize,
        operation: String,
        subject: String,
        state: ToolViewState,
        verification: Option<(String, String)>,
    },
    ToolRejected {
        operation: String,
        message: String,
    },
    LocalShell {
        item_index: usize,
    },
    Context {
        covered: u64,
        text: String,
        usage: Vec<ProviderUsageView>,
        elapsed_millis: Option<u64>,
        diagnostics: Vec<ProviderDiagnosticView>,
    },
    Review {
        state: ReviewStateView,
        workspace: String,
        target: String,
        commit_summary: Option<String>,
        branch: bool,
        scope: String,
        base: String,
        paths: String,
        child: String,
        provider_model: String,
        requests: String,
        usage: String,
        summary: String,
        coverage: Option<Vec<String>>,
    },
}

fn project_block((item_index, item): (usize, &ProductViewItem)) -> TranscriptBlock {
    let activity = match &item.content {
        ProductViewContent::Tool(tool) => Some(tool.turn_id.clone()),
        ProductViewContent::LocalShell(shell) => Some(shell.turn_id.clone()),
        _ => None,
    };
    let (notes, plan_summary) = match &item.content {
        ProductViewContent::Tool(tool) => (
            tool_notes(tool),
            (tool.operation == codepursuit_core::TASK_PLAN_OPERATION)
                .then(|| task_plan_summary_text(tool)),
        ),
        ProductViewContent::ToolRejected { message, .. } => (vec![message.clone()], None),
        _ => (Vec::new(), None),
    };
    let content = match &item.content {
        ProductViewContent::User {
            text, attachments, ..
        } => TranscriptBlockContent::User {
            text: text.clone(),
            attachments: attachments.clone(),
        },
        ProductViewContent::Assistant { text, .. } => {
            TranscriptBlockContent::Assistant { text: text.clone() }
        }
        ProductViewContent::ProviderObservation {
            attempt_id,
            items,
            omitted_items,
            omitted_bytes,
            ..
        } => TranscriptBlockContent::ProviderObservation {
            attempt: attempt_id.as_str().to_owned(),
            items: items.len(),
            omitted_items: *omitted_items,
            omitted_bytes: *omitted_bytes,
        },
        ProductViewContent::Tool(tool) => {
            let verification =
                verification_summary(tool).map(|summary| (summary.conclusion, summary.exit));
            TranscriptBlockContent::Tool {
                item_index,
                operation: operation_label(tool).to_owned(),
                subject: tool_subject(tool),
                state: tool.state,
                verification,
            }
        }
        ProductViewContent::ToolRejected {
            operation, message, ..
        } => TranscriptBlockContent::ToolRejected {
            operation: operation.clone(),
            message: message.clone(),
        },
        ProductViewContent::LocalShell(_) => TranscriptBlockContent::LocalShell { item_index },
        ProductViewContent::ContextSummary {
            covered_ledger_entries,
            text,
            usage,
            elapsed_millis,
            diagnostics,
            ..
        } => TranscriptBlockContent::Context {
            covered: *covered_ledger_entries,
            text: text.clone(),
            usage: usage.clone(),
            elapsed_millis: *elapsed_millis,
            diagnostics: diagnostics.clone(),
        },
        ProductViewContent::Review(review) => {
            let (requests, usage) = crate::review::outcome_metrics(review.result.as_ref());
            TranscriptBlockContent::Review {
                state: review.state,
                workspace: review.workspace_id.as_str().to_owned(),
                target: review.target.clone(),
                commit_summary: crate::view::review_pinned_summary(
                    review.branch.as_ref(),
                    review.resolved_head.as_deref(),
                    review.resolved_base.as_deref(),
                ),
                branch: review.branch.is_some(),
                scope: review.scope.clone(),
                base: review.resolved_base.as_deref().unwrap_or("none").to_owned(),
                paths: crate::review::coverage_display::selection(review),
                child: review.child_session_id.as_str().to_owned(),
                provider_model: format!("{}/{}", review.provider, review.model),
                requests,
                usage,
                summary: crate::review::review_summary(review.result.as_ref()),
                coverage: crate::review::coverage_display::review_lines(review),
            }
        }
    };
    TranscriptBlock {
        id: item.ledger_index,
        updated_at: item.updated_at,
        activity,
        notes,
        plan_summary,
        content,
        layout: None,
    }
}

struct BlockLayout {
    width: u16,
    lines: Vec<Line<'static>>,
    line_offsets: Vec<usize>,
    source_offsets: Option<Vec<Option<markdown::SourcePosition>>>,
    height: usize,
    dynamic: bool,
    detail_expanded: bool,
    links: Vec<(usize, markdown::LinkSpan)>,
}

fn ensure_block_layout(block: &mut TranscriptBlock, snapshot: &RenderSnapshot, width: u16) {
    let dynamic = block_has_process_live(&block.content, snapshot);
    let detail_expanded = match &block.content {
        TranscriptBlockContent::Review {
            branch, coverage, ..
        } => {
            snapshot.expanded_ids.contains(&block.id)
                || ((coverage.is_some() || *branch) && snapshot.expanded_activity)
        }
        TranscriptBlockContent::Context { .. } | TranscriptBlockContent::LocalShell { .. } => {
            snapshot.expanded_ids.contains(&block.id)
        }
        _ => false,
    };
    let needs_render = dynamic
        || block.layout.as_ref().is_none_or(|layout| {
            layout.width != width
                || layout.dynamic != dynamic
                || layout.detail_expanded != detail_expanded
        });
    if needs_render {
        let mut layout = if detail_expanded {
            block_layout(&block.content, snapshot, width, dynamic)
        } else if matches!(&block.content, TranscriptBlockContent::Context { .. }) {
            compact_context_layout(&block.content, width)
        } else if matches!(&block.content, TranscriptBlockContent::Review { .. }) {
            compact_review_layout(&block.content, width)
        } else if matches!(&block.content, TranscriptBlockContent::LocalShell { .. }) {
            compact_local_shell_layout(&block.content, snapshot, width, dynamic)
        } else {
            block_layout(&block.content, snapshot, width, dynamic)
        };
        layout.detail_expanded = detail_expanded;
        block.layout = Some(layout);
    }
}

fn block_has_process_live(block: &TranscriptBlockContent, snapshot: &RenderSnapshot) -> bool {
    match block {
        TranscriptBlockContent::Tool { item_index, .. } => {
            let ProductViewContent::Tool(tool) = &snapshot.view.items[*item_index].content else {
                unreachable!("a transcript Tool block points to a Tool view item");
            };
            super::process_output_for_tool(snapshot, tool).is_some()
        }
        TranscriptBlockContent::LocalShell { item_index } => {
            let ProductViewContent::LocalShell(shell) = &snapshot.view.items[*item_index].content
            else {
                unreachable!("a local shell transcript block points to a local shell item");
            };
            snapshot.process_live.as_ref().is_some_and(|output| {
                output.owner == crate::owner::ProcessOutputOwner::LocalShell(shell.turn_id.clone())
            })
        }
        _ => false,
    }
}

fn compact_local_shell_layout(
    block: &TranscriptBlockContent,
    snapshot: &RenderSnapshot,
    width: u16,
    dynamic: bool,
) -> BlockLayout {
    let TranscriptBlockContent::LocalShell { item_index } = block else {
        unreachable!("compact local shell layout called for a different block");
    };
    layout_lines(
        local_shell_lines(*item_index, snapshot, width, false),
        width,
        dynamic,
    )
}

fn layout_lines(lines: Vec<Line<'static>>, width: u16, dynamic: bool) -> BlockLayout {
    let mut line_offsets: Vec<usize> = Vec::with_capacity(lines.len() + 1);
    line_offsets.push(0);
    let mut height = 0;
    for line in &lines {
        let line_height = Paragraph::new(Text::from(line.clone()))
            .wrap(Wrap { trim: false })
            .line_count(width);
        height += line_height;
        line_offsets.push(height);
    }
    BlockLayout {
        width,
        lines,
        line_offsets,
        source_offsets: None,
        height,
        dynamic,
        detail_expanded: false,
        links: Vec::new(),
    }
}

fn compact_context_layout(block: &TranscriptBlockContent, width: u16) -> BlockLayout {
    let TranscriptBlockContent::Context { .. } = block else {
        unreachable!("compact context layout called for a non-context block");
    };
    layout_lines(
        vec![Line::from(Span::styled(
            super::changes::shorten(
                ui_text("  ▸ Context compacted", "  ▸ 上下文已压缩"),
                width as usize,
            ),
            style::muted(),
        ))],
        width,
        false,
    )
}

fn compact_review_layout(block: &TranscriptBlockContent, width: u16) -> BlockLayout {
    let TranscriptBlockContent::Review {
        state,
        workspace,
        target,
        commit_summary,
        branch,
        summary,
        coverage,
        ..
    } = block
    else {
        unreachable!("compact review layout called for a non-review block");
    };
    let mut links = Vec::new();
    let mut lines = vec![Line::from(vec![
        Span::styled("  ▸ ", style::emphasis()),
        Span::styled(
            format!("Review {state:?}"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" · {}", crate::terminal_text::terminal_text(workspace)),
            style::body(),
        ),
    ])];
    lines.push(Line::from(Span::styled(
        format!(
            "    {}",
            crate::terminal_text::terminal_text(commit_summary.as_ref().unwrap_or(target))
        ),
        style::muted(),
    )));
    if summary.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            ui_text("    Review summary unavailable", "    无法读取审查摘要"),
            style::muted(),
        )));
    } else {
        let body_start = lines.len();
        for (index, row) in markdown::render_linked(&review_markdown(summary), width)
            .into_iter()
            .enumerate()
        {
            links.extend(row.links.into_iter().map(|link| {
                (
                    body_start + index,
                    markdown::LinkSpan {
                        columns: link.columns,
                        target: link.target,
                    },
                )
            }));
            lines.push(row.line);
        }
    }
    if coverage.is_some() || *branch {
        lines.extend(markdown::plain_lines(
            if coverage.is_some() {
                ui_text("Ctrl+T: expand review evidence", "Ctrl+T 展开审查证据")
            } else {
                ui_text("Ctrl+T: expand review details", "Ctrl+T 展开审查详情")
            },
            width,
            "    ",
            style::muted(),
            style::muted(),
        ));
    }
    if *branch {
        lines.extend(markdown::plain_lines(
            ui_text(
                "F6 focus · F8 check status when idle",
                "F6 聚焦 · 空闲时按 F8 查看状态",
            ),
            width,
            "    ",
            style::muted(),
            style::muted(),
        ));
    }
    let mut layout = layout_lines(lines, width, false);
    layout.links = links;
    layout
}

fn render_layout_segment(
    frame: &mut Frame<'_>,
    area: Rect,
    segment_start: usize,
    viewport_start: usize,
    viewport_end: usize,
    layout: &BlockLayout,
) {
    let segment_end = segment_start.saturating_add(layout.height);
    let visible_start = segment_start.max(viewport_start);
    let visible_end = segment_end.min(viewport_end);
    if visible_start >= visible_end {
        return;
    }
    let local_start = visible_start - segment_start;
    let visible_height = visible_end - visible_start;
    let (line_start, line_end, scroll) = line_window(layout, local_start, visible_height);
    let paragraph = Paragraph::new(Text::from(&layout.lines[line_start..line_end]))
        .wrap(Wrap { trim: false })
        .scroll((scroll.min(u16::MAX as usize) as u16, 0));
    let y = (visible_start - viewport_start) as u16;
    let height = visible_height as u16;
    frame.render_widget(
        paragraph,
        Rect {
            x: area.x,
            y: area.y.saturating_add(y),
            width: area.width,
            height,
        },
    );
}

fn line_window(
    layout: &BlockLayout,
    local_start: usize,
    visible_height: usize,
) -> (usize, usize, usize) {
    let line_start = layout
        .line_offsets
        .partition_point(|offset| *offset <= local_start)
        - 1;
    let end_offset = local_start
        .saturating_add(visible_height)
        .min(layout.height);
    let line_end = layout
        .line_offsets
        .partition_point(|offset| *offset < end_offset);
    (
        line_start,
        line_end,
        local_start - layout.line_offsets[line_start],
    )
}

fn welcome_lines() -> Vec<Line<'static>> {
    vec![
        Line::default(),
        Line::from(vec![
            Span::styled("  ◆ ", style::emphasis()),
            Span::styled(
                ui_text("Ready to work", "可以开始了"),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            ui_text(
                "    Describe a change, investigation, or review.",
                "    说说你要修改、排查或审查的内容。",
            ),
            style::body(),
        )),
    ]
}

fn block_layout(
    block: &TranscriptBlockContent,
    snapshot: &RenderSnapshot,
    width: u16,
    dynamic: bool,
) -> BlockLayout {
    let mut links = Vec::new();
    let mut source_offsets = None;
    let lines = match block {
        TranscriptBlockContent::User { text, attachments } => {
            user_message_lines(text, attachments, width)
        }
        TranscriptBlockContent::Assistant { text } => {
            let mut lines = Vec::new();
            let mut sources = Vec::new();
            for (index, row) in markdown::render_linked(text, width).into_iter().enumerate() {
                links.extend(row.links.into_iter().map(|link| (index, link)));
                sources.push(row.source);
                lines.push(row.line);
            }
            source_offsets = Some(sources);
            lines
        }
        TranscriptBlockContent::ProviderObservation {
            attempt,
            items,
            omitted_items,
            omitted_bytes,
        } => {
            let mut lines = vec![
                Line::styled(
                    format!(
                        "  ◇ Unfinished provider output · {} retained item(s) · /partial",
                        items
                    ),
                    style::warning(),
                ),
                Line::styled(
                    format!("    Attempt {}", terminal_text(attempt)),
                    style::muted(),
                ),
            ];
            if *omitted_items > 0 {
                lines.push(Line::styled(
                    format!("    {omitted_items} items omitted ({omitted_bytes} bytes)"),
                    style::warning(),
                ));
            }
            lines
        }
        TranscriptBlockContent::Tool {
            item_index,
            operation,
            subject,
            state,
            verification,
        } => tool_compact_lines(
            *item_index,
            operation,
            subject,
            *state,
            verification.as_ref(),
            snapshot,
            width,
        ),
        TranscriptBlockContent::ToolRejected { operation, message } => {
            rejected_tool_lines(operation, message, width)
        }
        TranscriptBlockContent::LocalShell { item_index } => {
            local_shell_lines(*item_index, snapshot, width, true)
        }
        TranscriptBlockContent::Context {
            covered,
            text,
            usage,
            elapsed_millis,
            diagnostics,
        } => {
            let mut lines = vec![Line::from(vec![
                Span::styled("  ▾ ", style::emphasis()),
                Span::styled(ui_text("Context compacted", "上下文已压缩"), style::muted()),
            ])];
            lines.push(Line::from(Span::styled(
                format!("    Covers {covered} entries"),
                style::muted(),
            )));
            let summary = text.as_str();
            if summary.is_empty() {
                lines.push(Line::from(Span::styled(
                    ui_text("    Summary unavailable", "    无法读取摘要"),
                    style::muted(),
                )));
            } else {
                lines.extend(markdown::plain_lines(
                    summary,
                    width,
                    "    ",
                    style::muted(),
                    style::body(),
                ));
            }
            if let Some(elapsed_millis) = elapsed_millis {
                lines.push(Line::from(Span::styled(
                    format!("    Summary elapsed (local) · {elapsed_millis} ms"),
                    style::muted(),
                )));
            }
            for usage in usage
                .iter()
                .filter(|usage| usage.finality == UsageFinalityView::Final)
            {
                let mut counters = Vec::new();
                if let Some(tokens) = usage.input_tokens {
                    counters.push(format!("input {tokens}"));
                }
                if let Some(tokens) = usage.output_tokens {
                    counters.push(format!("output {tokens}"));
                }
                if let Some(tokens) = usage.cache_creation_input_tokens {
                    counters.push(format!("cache creation {tokens}"));
                }
                if let Some(tokens) = usage.cached_input_tokens {
                    counters.push(format!("cache read {tokens}"));
                }
                if let Some(tokens) = usage.reasoning_tokens {
                    counters.push(format!("reasoning {tokens}"));
                }
                if let Some(tokens) = usage.total_tokens {
                    counters.push(format!("total {tokens}"));
                }
                let source = match usage.source {
                    crate::UsageSourceView::ProviderReported => "Provider usage",
                    crate::UsageSourceView::LocalEstimate => "Local estimate",
                };
                let detail = if counters.is_empty() {
                    source.to_owned()
                } else {
                    format!("{source} · {}", counters.join(", "))
                };
                lines.push(Line::from(Span::styled(
                    format!("    {detail}"),
                    style::muted(),
                )));
            }
            for diagnostic in diagnostics {
                lines.push(Line::from(Span::styled(
                    format!(
                        "    Provider diagnostic · {} ({:?})",
                        crate::terminal_text::terminal_text(&diagnostic.human_summary()),
                        diagnostic.disposition
                    ),
                    style::muted(),
                )));
            }
            lines
        }
        TranscriptBlockContent::Review {
            state,
            workspace,
            target,
            commit_summary,
            branch,
            scope,
            base,
            paths,
            child,
            provider_model,
            requests,
            usage,
            summary,
            coverage,
        } => review_lines(
            *state,
            workspace,
            target,
            commit_summary.is_some(),
            *branch,
            scope,
            base,
            paths,
            child,
            provider_model,
            requests,
            usage,
            summary,
            coverage.as_deref(),
            width,
            &mut links,
        ),
    };
    let mut layout = layout_lines(lines, width, dynamic);
    layout.links = links;
    layout.source_offsets = source_offsets;
    layout
}

fn local_shell_lines(
    item_index: usize,
    snapshot: &RenderSnapshot,
    width: u16,
    expanded: bool,
) -> Vec<Line<'static>> {
    let ProductViewContent::LocalShell(shell) = &snapshot.view.items[item_index].content else {
        unreachable!("a local shell transcript block points to a local shell item");
    };
    let details = crate::tool_output::local_shell_preview(shell.outcome, shell.result.as_ref());
    let scope = match shell.scope {
        codepursuit_protocol::LocalShellScope::Workspace => "workspace",
        codepursuit_protocol::LocalShellScope::Host => "host",
    };
    let status = details
        .first()
        .and_then(|line| line.strip_prefix("outcome: "))
        .unwrap_or("running");
    let command = shell.command.replace(['\n', '\t'], " ");
    let prefix = "  ◇ ! ";
    let suffix = format!("  · {scope} · {status}");
    let command_width = (width as usize)
        .saturating_sub(UnicodeWidthStr::width(prefix))
        .saturating_sub(UnicodeWidthStr::width(suffix.as_str()));
    let command = super::changes::shorten(&command, command_width);
    let mut lines = vec![Line::from(vec![
        Span::styled(prefix, style::emphasis()),
        Span::styled(
            crate::terminal_text::terminal_text(&command).into_owned(),
            style::body().add_modifier(Modifier::BOLD),
        ),
        Span::styled(suffix, style::muted()),
    ])];
    if expanded {
        lines.extend(shell_plain_lines(
            &format!("command: {}", shell.command),
            width,
        ));
    }

    let mut stdout_lines = 0;
    let mut stderr_lines = 0;
    for detail in &details {
        if detail.starts_with("sandbox:")
            || detail.starts_with("filesystem:")
            || detail.starts_with("network:")
            || detail.starts_with("outcome: ")
        {
            if expanded && !detail.starts_with("outcome: ") {
                lines.extend(shell_plain_lines(detail, width));
            }
            continue;
        }
        if detail.starts_with("stdout:") {
            stdout_lines += 1;
            if !expanded && stdout_lines > 2 {
                continue;
            }
        } else if detail.starts_with("stderr:") {
            stderr_lines += 1;
            if !expanded && stderr_lines > 2 {
                continue;
            }
        }
        if expanded && (detail.starts_with("stdout:") || detail.starts_with("stderr:")) {
            continue;
        }
        lines.extend(shell_plain_lines(detail, width));
    }

    if expanded
        && let Some(result) = shell.result.as_ref()
        && result.sensitivity() != codepursuit_protocol::ToolResultSensitivity::Sensitive
        && let codepursuit_protocol::ToolResultContent::Json(json) = result.content()
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(json)
    {
        for stream in ["stdout", "stderr"] {
            let text = value
                .get(stream)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let gap = crate::tool_output::capture_gap(&value, stream);
            let omitted = value
                .get(format!("{stream}_omitted_bytes"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            if text.is_empty() && gap.is_none() && omitted == 0 {
                continue;
            }
            lines.push(Line::from(Span::styled(
                format!("    {stream}"),
                style::muted(),
            )));
            if let Some(gap) = gap {
                lines.extend(shell_plain_lines(&gap, width));
            }
            if omitted > 0 {
                lines.extend(shell_plain_lines(
                    &format!("{stream}: {omitted} bytes unavailable (no retained artifact)"),
                    width,
                ));
            }
            if !text.is_empty() {
                let escaped_text = text.replace('\t', "\\t");
                let safe_text = crate::terminal_text::terminal_text(&escaped_text);
                lines.extend(markdown::plain_lines(
                    &safe_text,
                    width,
                    "    │ ",
                    style::muted(),
                    style::body(),
                ));
            }
        }
    }
    if let Some(output) = snapshot.process_live.as_ref().filter(|output| {
        output.owner == crate::owner::ProcessOutputOwner::LocalShell(shell.turn_id.clone())
    }) {
        for (stream, text, omitted) in [
            (
                "stdout",
                output.stdout.as_str(),
                output.stdout_omitted_bytes,
            ),
            (
                "stderr",
                output.stderr.as_str(),
                output.stderr_omitted_bytes,
            ),
        ] {
            if omitted > 0 {
                lines.extend(shell_plain_lines(
                    &format!("{stream}: … {omitted} earlier bytes omitted"),
                    width,
                ));
            }
            for line in crate::tool_output::tail(text, if expanded { 6 } else { 2 }) {
                lines.extend(shell_plain_lines(&format!("{stream}: {line}"), width));
            }
        }
    }
    lines
}

fn shell_plain_lines(text: &str, width: u16) -> Vec<Line<'static>> {
    let escaped_text = text.replace('\t', "\\t");
    let text = crate::terminal_text::terminal_text(&escaped_text);
    markdown::plain_lines(&text, width, "    │ ", style::muted(), style::body())
}

fn review_markdown(summary: &str) -> std::borrow::Cow<'_, str> {
    let breaks = crate::review::findings::display_line_breaks(summary);
    if breaks.is_empty() {
        return std::borrow::Cow::Borrowed(summary);
    }
    let mut display = String::with_capacity(summary.len() + 2 * breaks.len());
    let mut start = 0;
    for offset in breaks {
        display.push_str(&summary[start..offset]);
        display.push_str("  ");
        start = offset;
    }
    display.push_str(&summary[start..]);
    std::borrow::Cow::Owned(display)
}

#[allow(clippy::too_many_arguments)]
fn review_lines(
    state: ReviewStateView,
    workspace: &str,
    target: &str,
    historical: bool,
    branch: bool,
    scope: &str,
    base: &str,
    paths: &str,
    child: &str,
    provider_model: &str,
    requests: &str,
    usage: &str,
    summary: &str,
    coverage: Option<&[String]>,
    width: u16,
    links: &mut Vec<(usize, markdown::LinkSpan)>,
) -> Vec<Line<'static>> {
    let workspace = crate::terminal_text::terminal_text(workspace);
    let target = crate::terminal_text::terminal_text(target);
    let scope = crate::terminal_text::terminal_text(scope);
    let base = crate::terminal_text::terminal_text(base);
    let paths = crate::terminal_text::terminal_text(paths);
    let child = crate::terminal_text::terminal_text(child);
    let provider_model = crate::terminal_text::terminal_text(provider_model);
    let requests = crate::terminal_text::terminal_text(requests);
    let usage = crate::terminal_text::terminal_text(usage);
    let normalized_summary = if summary.contains("\r\n") {
        std::borrow::Cow::Owned(summary.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(summary)
    };
    let summary = crate::terminal_text::terminal_text(&normalized_summary);
    let mut lines = vec![Line::from(vec![
        Span::styled("  ▾ ", style::emphasis()),
        Span::styled(
            format!("Review {state:?}"),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" · {target}"), style::body()),
    ])];
    lines.push(Line::from(Span::styled(
        format!("    workspace={workspace} · scope={scope} · child={child} · requests={requests} · usage={usage}"),
        style::muted(),
    )));
    let base = if historical {
        String::new()
    } else {
        format!(" · base={base}")
    };
    lines.push(Line::from(Span::styled(
        format!("    paths={paths}{base} · provider/model={provider_model}"),
        style::muted(),
    )));

    let body_start = lines.len();
    let body_width = width.saturating_sub(4).max(1);
    for (index, row) in markdown::render_linked(&review_markdown(&summary), body_width)
        .into_iter()
        .enumerate()
    {
        let mut spans = vec![Span::raw("    ")];
        spans.extend(row.line.spans);
        lines.push(Line::from(spans));
        links.extend(row.links.into_iter().map(|link| {
            (
                body_start + index,
                markdown::LinkSpan {
                    columns: (link.columns.start + 4)..(link.columns.end + 4),
                    target: link.target,
                },
            )
        }));
    }
    if branch {
        lines.extend(markdown::plain_lines(
            ui_text(
                "F6 focus · F8 check status when idle",
                "F6 聚焦 · 空闲时按 F8 查看状态",
            ),
            width,
            "    ",
            style::muted(),
            style::muted(),
        ));
        lines.extend(markdown::plain_lines(
            &format!("/review --status {child}"),
            width,
            "    ",
            style::muted(),
            style::muted(),
        ));
    }
    append_coverage_lines(&mut lines, coverage, width);
    lines
}

fn append_coverage_lines(lines: &mut Vec<Line<'static>>, coverage: Option<&[String]>, width: u16) {
    if let Some(coverage) = coverage {
        for line in coverage {
            lines.extend(markdown::plain_lines(
                line,
                width,
                "    ",
                style::muted(),
                style::muted(),
            ));
        }
    }
}

fn rejected_tool_lines(operation: &str, message: &str, width: u16) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(vec![
        Span::styled("  ✗ ", style::error()),
        Span::styled(
            operation.to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(ui_text("  not executed", "  未执行"), style::muted()),
    ])];
    lines.extend(markdown::plain_lines(
        message,
        width,
        "    │ ",
        style::muted(),
        style::body(),
    ));
    lines
}

fn user_message_lines(
    text: &str,
    attachments: &[InputAttachmentView],
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(Span::styled(
        ui_text("  You", "  你"),
        style::emphasis(),
    ))];
    lines.extend(markdown::plain_lines(
        text,
        width,
        "  │ ",
        style::emphasis(),
        style::body(),
    ));
    for attachment in attachments {
        let range = match (attachment.line_start, attachment.line_end) {
            (Some(start), Some(end)) => format!(" [L{start}-L{end}]"),
            (None, None) => String::new(),
            _ => unreachable!("attachment range endpoints are paired in accepted history"),
        };
        lines.push(Line::from(vec![
            Span::styled("  📎 ", style::warning()),
            Span::styled(
                format!(
                    "{}{} · {} · {} B",
                    crate::terminal_text::terminal_text(&attachment.path),
                    range,
                    attachment.media_type,
                    attachment.size_bytes
                ),
                style::body(),
            ),
        ]));
        if let Some(origin) = &attachment.image_origin {
            lines.push(Line::from(Span::styled(
                format!(
                    "    {}×{} {} · original {}×{} retained",
                    origin.result_width,
                    origin.result_height,
                    if origin.transform.is_some() {
                        "transformed PNG"
                    } else {
                        "original PNG"
                    },
                    origin.original_width,
                    origin.original_height
                ),
                style::muted(),
            )));
        }
    }
    lines
}

#[cfg(test)]
thread_local! {
    static MARKDOWN_LINES_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn live_markdown_lines(
    text: &str,
    width: u16,
    highlights: &mut markdown::CodeHighlights,
) -> Vec<markdown::LinkedLine> {
    #[cfg(test)]
    MARKDOWN_LINES_COUNT.with(|count| count.set(count.get() + 1));
    markdown::render_live(text, width, highlights)
}

fn tool_compact_lines(
    item_index: usize,
    operation: &str,
    subject: &str,
    state: ToolViewState,
    verification: Option<&(String, String)>,
    snapshot: &RenderSnapshot,
    width: u16,
) -> Vec<Line<'static>> {
    let (symbol, state_style, state_label) =
        if operation == BACKGROUND_VERIFICATION_LABEL && state == ToolViewState::Succeeded {
            (
                "○",
                style::muted(),
                ui_text("launch accepted", "启动请求已接收"),
            )
        } else {
            let (symbol, style) = tool_state_symbol(state);
            (symbol, style, tool_state_label(state))
        };
    let mut spans = vec![
        Span::styled(format!("  {symbol} "), state_style),
        Span::styled(
            operation_text(operation).to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ];
    let state_text = verification.map_or_else(
        || state_label.to_owned(),
        |(conclusion, exit)| format!("{conclusion} · exit {exit}"),
    );
    let status = Span::styled(format!("  · {state_text}"), state_style);
    let subject_width = (width as usize)
        .saturating_sub(spans.iter().map(Span::width).sum::<usize>() + status.width() + 2);
    let subject = super::changes::shorten(&subject.replace(['\n', '\t'], " "), subject_width);
    if !subject.is_empty() {
        spans.push(Span::styled(format!("  {subject}"), style::body()));
    }
    spans.push(status);
    let mut lines = vec![Line::from(spans)];

    let tool = match &snapshot.view.items[item_index].content {
        ProductViewContent::Tool(tool) => tool,
        _ => unreachable!("the Tool transcript block points to a Tool"),
    };
    if tool.operation == codepursuit_core::TASK_PLAN_OPERATION {
        lines.extend(task_plan_lines(tool, width));
    }
    let mut output_lines = Vec::new();
    if tool.outcome.is_some() {
        output_lines = crate::tool_output::preview(tool);
    } else if let Some(output) = super::process_output_for_tool(snapshot, tool) {
        if output.stdout_omitted_bytes > 0 || output.stderr_omitted_bytes > 0 {
            output_lines.push(format!(
                "… {} earlier bytes omitted",
                output.stdout_omitted_bytes + output.stderr_omitted_bytes
            ));
        }
        output_lines.extend(crate::tool_output::tail(&output.stdout, 4));
        output_lines.extend(crate::tool_output::tail(&output.stderr, 3));
    }
    let mut rows = output_lines
        .into_iter()
        .flat_map(|line| {
            markdown::plain_lines(&line, width, "    │ ", style::muted(), style::body())
        })
        .collect::<Vec<_>>();
    // Bound visual rows as well as source lines, so one long compiler line cannot fill the TUI.
    if rows.len() > 8 {
        rows.drain(3..rows.len() - 4);
        rows.insert(3, Line::from(Span::styled("    │ …", style::muted())));
    }
    lines.extend(rows);
    lines
}

fn current_attempt_rejected(
    snapshot: &RenderSnapshot,
    attempt_id: &codepursuit_protocol::ModelAttemptId,
) -> bool {
    snapshot
        .view
        .current_attempt
        .as_ref()
        .is_some_and(|attempt| {
            &attempt.attempt_id == attempt_id && attempt.response_rejection.is_some()
        })
}

fn saved_observation(
    snapshot: &RenderSnapshot,
    attempt_id: &codepursuit_protocol::ModelAttemptId,
) -> bool {
    matches!(snapshot.view.provider_observation(attempt_id),
        Some(ProductViewContent::ProviderObservation { items, .. }) if !items.is_empty())
}

fn provider_activity_lines(stopped: bool, rejected: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if stopped {
        lines.push(Line::styled(
            if rejected {
                ui_text(
                    "  ◇ Response was not accepted locally",
                    "  ◇ 本地未接收这次回复",
                )
            } else {
                ui_text(
                    "  ◇ Unfinished response is not saved",
                    "  ◇ 未完成的回复尚未保存",
                )
            },
            style::warning(),
        ));
    }
    lines
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LivePresentation {
    Compaction,
    Active,
    Rejected,
    SavedObservation,
    Unfinished,
}

impl LivePresentation {
    fn for_snapshot(live: &ProviderLiveSignal, snapshot: &RenderSnapshot) -> Self {
        if snapshot.view.last_context.as_ref().is_some_and(|context| {
            context.kind == crate::ContextDispatchKindView::Compaction
                && context.attempt_id == live.attempt_id
        }) {
            Self::Compaction
        } else if super::turn_active(snapshot) {
            Self::Active
        } else if current_attempt_rejected(snapshot, &live.attempt_id) {
            Self::Rejected
        } else if saved_observation(snapshot, &live.attempt_id) {
            Self::SavedObservation
        } else {
            Self::Unfinished
        }
    }
}

fn live_lines(
    live: &ProviderLiveSignal,
    presentation: LivePresentation,
    width: u16,
    cached_body: Option<Vec<markdown::LinkedLine>>,
    highlights: &mut markdown::CodeHighlights,
) -> (Vec<markdown::LinkedLine>, std::ops::Range<usize>) {
    let mut lines = Vec::new();
    let (stopped, message) = match presentation {
        LivePresentation::Compaction => return (lines, 0..0),
        LivePresentation::Active => (false, None),
        LivePresentation::Rejected => (
            true,
            Some(ui_text(
                "  ◇ response was not accepted locally",
                "  ◇ 本地未接收这次回复",
            )),
        ),
        LivePresentation::SavedObservation => (
            true,
            Some(ui_text(
                "  ◇ unfinished output observation saved · /partial",
                "  ◇ 已保存未完成的输出 · /partial",
            )),
        ),
        LivePresentation::Unfinished => (
            true,
            Some(ui_text(
                "  ◇ unfinished response is not saved",
                "  ◇ 未完成的回复尚未保存",
            )),
        ),
    };
    if let Some(message) = message {
        lines.push(markdown::LinkedLine {
            line: Line::styled(message, style::warning()),
            ..Default::default()
        });
    }
    let body_start = lines.len();
    if !live.assistant_text.is_empty() {
        // The sticky header already carries the activity phase. A transcript
        // status row here disappears when the same text is committed, moving
        // the live tail by one row at the durable boundary.
        lines.extend(
            cached_body
                .unwrap_or_else(|| live_markdown_lines(&live.assistant_text, width, highlights)),
        );
    } else if !live.public_reasoning.is_empty() {
        *highlights = markdown::CodeHighlights::default();
        lines.push(markdown::LinkedLine {
            line: Line::from(vec![
                Span::styled("  ● ", style::warning()),
                Span::styled(first_line(&live.public_reasoning).to_owned(), style::body()),
            ]),
            ..Default::default()
        });
    } else {
        *highlights = markdown::CodeHighlights::default();
    }
    let body_end = if live.assistant_text.is_empty() {
        body_start
    } else {
        lines.len()
    };
    for tool in &live.tool_calls {
        lines.push(markdown::LinkedLine {
            line: Line::from(vec![
                Span::styled("  ○ ", style::warning()),
                Span::styled(
                    tool.name.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    if stopped {
                        ui_text("  not executed", "  未执行")
                    } else {
                        ui_text("  proposed", "  已提议")
                    },
                    style::muted(),
                ),
            ]),
            ..Default::default()
        });
    }
    (lines, body_start..body_end)
}

fn task_plan_lines(tool: &ToolView, width: u16) -> Vec<Line<'static>> {
    let Ok(arguments) = serde_json::from_str::<serde_json::Value>(&tool.arguments) else {
        return vec![Line::from(Span::styled(
            ui_text("    Plan details unavailable", "    无法读取计划详情"),
            style::warning(),
        ))];
    };
    let Some(steps) = arguments.get("steps").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut lines = vec![task_plan_summary_line_from_steps(steps, width)];
    if tool.state == ToolViewState::Succeeded {
        // Keep the durable plan at the task.plan tool's position. The latest
        // ProductView snapshot remains available to the inspector, but is not
        // painted ahead of older user turns.
        for step in steps.iter().take(8) {
            let status = step
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("pending");
            let marker = match status {
                "completed" => "✓",
                "in_progress" => "›",
                _ => "·",
            };
            let description = step
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .replace(['\n', '\t'], " ");
            lines.push(Line::from(vec![
                Span::styled(format!("      {marker} "), style::emphasis()),
                Span::styled(
                    super::changes::shorten(&description, (width as usize).saturating_sub(8)),
                    style::body(),
                ),
            ]));
        }
        if steps.len() > 8 {
            lines.push(Line::from(Span::styled(
                format!("      … {} more steps", steps.len() - 8),
                style::muted(),
            )));
        }
    }
    lines
}

fn task_plan_summary_line(tool: &ToolView, width: u16) -> Option<Line<'static>> {
    let arguments = serde_json::from_str::<serde_json::Value>(&tool.arguments).ok()?;
    let steps = arguments.get("steps")?.as_array()?;
    Some(task_plan_summary_line_from_steps(steps, width))
}

fn task_plan_summary_line_from_steps(steps: &[serde_json::Value], width: u16) -> Line<'static> {
    let completed = steps
        .iter()
        .filter(|step| step.get("status").and_then(serde_json::Value::as_str) == Some("completed"))
        .count();
    let current = steps
        .iter()
        .find(|step| step.get("status").and_then(serde_json::Value::as_str) == Some("in_progress"))
        .or_else(|| {
            steps.iter().find(|step| {
                step.get("status").and_then(serde_json::Value::as_str) == Some("pending")
            })
        })
        .and_then(|step| step.get("description").and_then(serde_json::Value::as_str));
    let status = if !steps.is_empty() && completed == steps.len() {
        "complete".to_owned()
    } else {
        current
            .map(|step| super::changes::shorten(&step.replace(['\n', '\t'], " "), width as usize))
            .unwrap_or_else(|| "pending".to_owned())
    };
    Line::from(vec![
        Span::styled("    Plan ", style::emphasis()),
        Span::styled(format!("{completed}/{}", steps.len()), style::body()),
        Span::styled(format!(" · {status}"), style::body()),
    ])
}

pub(super) fn tool_arguments(tool: &ToolView) -> String {
    if tool.operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
        tool.arguments.clone()
    } else {
        pretty_json(&crate::tool_output::display_arguments(tool))
    }
}

pub(super) fn pretty_json(json: &str) -> String {
    let value: serde_json::Value =
        serde_json::from_str(json).expect("canonical Tool JSON remains valid");
    serde_json::to_string_pretty(&value).expect("canonical Tool JSON remains serializable")
}

pub(super) fn tool_state_symbol(state: ToolViewState) -> (&'static str, Style) {
    match state {
        ToolViewState::Pending | ToolViewState::Prepared => ("○", style::muted()),
        ToolViewState::ApprovalPending | ToolViewState::UserInputPending => ("◆", style::warning()),
        ToolViewState::Running => ("●", style::warning()),
        ToolViewState::Succeeded => ("✓", style::success()),
        ToolViewState::Cancelled | ToolViewState::Denied | ToolViewState::Interrupted => {
            ("─", style::muted())
        }
        ToolViewState::TimedOut | ToolViewState::Failed | ToolViewState::OutcomeUnknown => {
            ("✗", style::error())
        }
    }
}

pub(super) fn tool_state_label(state: ToolViewState) -> &'static str {
    match state {
        ToolViewState::Pending => ui_text("pending", "待处理"),
        ToolViewState::ApprovalPending => ui_text("approval required", "待审批"),
        ToolViewState::UserInputPending => ui_text("answer required", "待回答"),
        ToolViewState::Prepared => ui_text("prepared", "已就绪"),
        ToolViewState::Running => ui_text("running", "运行中"),
        ToolViewState::Succeeded => ui_text("done", "已完成"),
        ToolViewState::Cancelled => ui_text("cancelled", "已取消"),
        ToolViewState::TimedOut => ui_text("timed out", "已超时"),
        ToolViewState::Failed => ui_text("failed", "失败"),
        ToolViewState::OutcomeUnknown => ui_text("outcome unknown", "结果未知"),
        ToolViewState::Denied => ui_text("denied", "已拒绝"),
        ToolViewState::Interrupted => ui_text("interrupted", "已中断"),
    }
}

struct VerificationSummary {
    conclusion: String,
    exit: String,
}

fn verification_summary(tool: &ToolView) -> Option<VerificationSummary> {
    let summary = crate::tool_output::verification_summary(tool)?;
    Some(VerificationSummary {
        conclusion: summary.conclusion,
        exit: summary
            .exit_code
            .map_or_else(|| "none".to_owned(), |exit| exit.to_string()),
    })
}

pub(super) fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{ProviderActivity, ProviderActivityStage};
    use crate::{EffectRecoveryView, ToolEffectView, ToolPrincipalKindView};
    use codepursuit_protocol::{CanonicalToolOutcome, ToolResultSensitivity};
    use codepursuit_protocol::{EffectId, ModelAttemptId, ToolCallId, TurnId};

    #[test]
    fn markdown_keeps_lists_inline_code_and_fences_visible() {
        let source = "# Result\n- changed `src/main.rs`\n```rust\nfn main() {}\n```";
        let lines = markdown::render(source, 80);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Result"));
        assert!(text.contains("• changed src/main.rs"));
        assert!(text.contains("fn main() {}"));
    }

    #[test]
    fn user_message_wrap_keeps_the_transcript_prefix_on_cjk_continuations() {
        let lines = user_message_lines(
            "这是一段很长的用户输入，需要在窄终端继续保持竖线。",
            &[],
            18,
        );
        assert!(lines.len() > 2);
        assert!(lines[0].to_string().contains("You"));
        assert!(
            lines[1..]
                .iter()
                .all(|line| line.to_string().starts_with("  │ "))
        );
        assert!(
            lines[1..]
                .iter()
                .flat_map(|line| line.spans.iter())
                .all(|span| matches!(span.style.bg, None | Some(ratatui::style::Color::Reset)))
        );
    }

    #[test]
    fn user_history_shows_attachment_metadata_without_content() {
        let attachment = InputAttachmentView {
            path: "docs/read\u{1b}[2J me.md".to_owned(),
            media_type: "text/plain".to_owned(),
            size_bytes: 42,
            digest_sha256: "digest-is-inspector-only".to_owned(),
            line_start: Some(4),
            line_end: Some(6),
            image_origin: None,
        };
        let lines = user_message_lines("inspect this", &[attachment], 80);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains('\u{1b}'),
            "attachment paths cannot emit terminal controls"
        );
        assert!(text.contains("📎 docs/read\\u{001B}[2J me.md [L4-L6] · text/plain · 42 B"));
        assert!(!text.contains("digest-is-inspector-only"));
    }

    #[test]
    fn lsp_inspection_shows_the_query_without_dumping_its_document_snapshot() {
        let mut tool = tool();
        tool.principal_kind = crate::ToolPrincipalKindView::Lsp;
        tool.operation = "lsp.definition.v1".to_owned();
        tool.arguments = serde_json::json!({"query":"definition", "document":{"path":"src/main.rs", "text":"source content", "version":1}, "position":{"line":0,"character":5}}).to_string();
        assert_eq!(operation_label(&tool), "Definition");
        assert_eq!(tool_subject(&tool), "src/main.rs");
        let detail = tool_arguments(&tool);
        assert!(detail.contains("snapshot_bytes") && detail.contains("src/main.rs"));
        assert!(!detail.contains("source content"));
        assert!(
            tool.arguments.contains("source content"),
            "inspection must not change the immutable snapshot"
        );
    }

    #[test]
    fn rejected_tool_is_explicitly_marked_not_executed() {
        let lines = rejected_tool_lines("workspace.patch", "approval policy denied", 80);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("workspace.patch  not executed"));
        assert!(text.contains("approval policy denied"));
    }

    #[test]
    fn denial_note_is_shown_in_history_and_terminal_controls_are_escaped() {
        let mut tool = tool();
        tool.approval = Some(crate::view::ApprovalView {
            approval_id: codepursuit_protocol::ApprovalId::new("approval-note-history").unwrap(),
            decision: Some(codepursuit_protocol::ApprovalDecision::Deny),
            rejection_note: Some("fix the permissions\u{001b}[2J carefully".to_owned()),
            permission_rule_id: None,
        });
        let notes = tool_notes(&tool);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("Denial note: fix the permissions\\u{001B}[2J carefully"));
        assert!(!notes[0].contains('\u{001b}'));
    }

    #[test]
    fn historical_review_coverage_expands_with_ctrl_t_and_remains_scrollable() {
        let child = format!("research-{}", "a".repeat(64));
        let path = "src/unsafe\n\u{1b}[31m\u{202e}.rs";
        let summary = format!("first finding {} final finding", "detail ".repeat(100));
        let mut content = serde_json::json!({
            "summary": summary,
            "historical_file_coverage": {
                "files": [
                    {"path": path, "selected": true,
                     "head": {"kind": "partial", "read_bytes": 7, "size_bytes": 20},
                     "base": {"kind": "complete", "read_bytes": 11, "size_bytes": 11}},
                    {"path": "context.rs", "selected": false, "head": {"kind": "name_only"}}
                ],
                "omitted_paths": 2,
                "patches": [
                    {"path": null, "diff_version": format!("sha256:{}", "a".repeat(64)),
                     "kind": "partial", "read_bytes": 50, "size_bytes": 100,
                     "read_ranges": [[20, 50], [80, 100]], "utf8_replacements": 2},
                    {"path": path, "diff_version": format!("sha256:{}", "b".repeat(64)),
                     "kind": "complete", "read_bytes": 45, "size_bytes": 45,
                     "utf8_replacements": 0},
                    {"path": "empty-tail.rs", "diff_version": format!("sha256:{}", "c".repeat(64)),
                     "kind": "partial", "read_bytes": 0, "size_bytes": 100,
                     "read_ranges": [], "utf8_replacements": 0}
                ],
                "omitted_patches": 3
            }
        });
        let make_result = |value: &serde_json::Value| {
            codepursuit_protocol::ToolResult::json(
                value.to_string(),
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
            )
            .unwrap()
        };
        let item = ProductViewItem {
            ledger_index: 55,
            updated_at: 55,
            content: ProductViewContent::Review(Box::new(crate::ReviewView {
                turn_id: TurnId::new("coverage-tui-turn").unwrap(),
                workspace_id: codepursuit_protocol::WorkspaceId::new("review-root").unwrap(),
                target: "commit head (first parent baseline)".to_owned(),
                task: "review".to_owned(),
                scope: "commit".to_owned(),
                resolved_base: Some("baseline".to_owned()),
                resolved_head: Some("head".to_owned()),
                branch: None,
                selected_paths: vec![path.to_owned()],
                child_session_id: codepursuit_protocol::SessionId::new(&child).unwrap(),
                provider: "fixture".to_owned(),
                model: "fixture".to_owned(),
                state: crate::ReviewStateView::Completed,
                result: Some(make_result(&content)),
            })),
        };
        let mut snapshot = snapshot(&[]);
        let mut block = project_block((0, &item));
        let text = |block: &TranscriptBlock| {
            block
                .layout
                .as_ref()
                .unwrap()
                .lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let normalize = |text: &str| {
            text.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
        };
        ensure_block_layout(&mut block, &snapshot, 32);
        let collapsed = normalize(&text(&block));
        assert!(collapsed.contains(&normalize(&summary)), "{collapsed}");
        assert!(
            collapsed.contains("Ctrl+T:expandreviewevidence"),
            "{collapsed}"
        );
        assert!(
            !collapsed.contains("context.rs") && !collapsed.contains("Omittedpaths"),
            "{collapsed}"
        );

        // Ctrl+T sets the same expanded_activity field used by the transcript layout.
        snapshot.expanded_activity = true;
        ensure_block_layout(&mut block, &snapshot, 32);
        let expanded = text(&block);
        let compact = normalize(&expanded);
        assert!(compact.contains(&normalize(&summary)), "{expanded}");
        assert!(
            compact.contains(&normalize(&format!("selected: {path:?}"))),
            "{expanded}"
        );
        assert!(
            compact.contains("head:partial7/20uniquebytes·baseline:complete11/11uniquebytes"),
            "{expanded}"
        );
        assert!(
            compact.contains("context:\"context.rs\"head:nameonly·baseline:norecord"),
            "{expanded}"
        );
        assert!(
            compact.contains("fullcomparison·partial50/100bytes·readranges20..50,80..100"),
            "{expanded}"
        );
        assert!(
            compact.contains(&normalize(&format!("path filter: {path:?}")))
                && compact.contains("complete45/45bytes"),
            "{expanded}"
        );
        assert!(
            compact.contains("partial0/100bytes·readrangesnone")
                && compact.contains("UTF-8replacementsinfullpatch:2")
                && compact.contains("versionsha256:aaaaaaaaaaaa…"),
            "{expanded}"
        );
        assert!(compact.contains("Omittedpaths:2"), "{expanded}");
        assert!(compact.contains("Omittedpatches:3"), "{expanded}");
        assert_eq!(compact.matches("Inspectchild:").count(), 1, "{expanded}");
        assert!(
            compact.contains(&format!(
                "codepursuitinspect--configCONFIG--research{child}"
            )),
            "{expanded}"
        );
        assert!(
            !expanded.contains('\u{1b}') && !expanded.contains('\u{202e}'),
            "{expanded}"
        );
        assert!(block.layout.as_ref().unwrap().height > block.layout.as_ref().unwrap().lines.len());

        let mut reopened = project_block((0, &item));
        ensure_block_layout(&mut reopened, &snapshot, 32);
        assert_eq!(text(&reopened), expanded);
        snapshot.expanded_activity = false;
        ensure_block_layout(&mut block, &snapshot, 32);
        assert_eq!(normalize(&text(&block)), collapsed);

        let coverage = content["historical_file_coverage"].as_object_mut().unwrap();
        coverage.remove("patches");
        coverage.remove("omitted_patches");
        let mut old_item = item.clone();
        if let ProductViewContent::Review(review) = &mut old_item.content {
            review.result = Some(make_result(&content));
        }
        let mut old = project_block((0, &old_item));
        ensure_block_layout(&mut old, &snapshot, 32);
        assert!(normalize(&text(&old)).contains("Ctrl+T:expandreviewevidence"));
        snapshot.expanded_activity = true;
        ensure_block_layout(&mut old, &snapshot, 32);
        assert!(!normalize(&text(&old)).contains("Historicalpatchevidence"));
        snapshot.expanded_activity = false;

        content
            .as_object_mut()
            .unwrap()
            .remove("historical_file_coverage");
        let mut legacy = item.clone();
        if let ProductViewContent::Review(review) = &mut legacy.content {
            review.result = Some(make_result(&content));
        }
        let mut legacy = project_block((0, &legacy));
        ensure_block_layout(&mut legacy, &snapshot, 32);
        let legacy = normalize(&text(&legacy));
        assert!(legacy.contains(&normalize(&summary)), "{legacy}");
        assert!(
            !legacy.contains("historicalfileevidence") && !legacy.contains("norecord"),
            "{legacy}"
        );
    }

    #[test]
    fn review_transcript_shows_finding_and_compact_facts_without_context_header() {
        let result = codepursuit_protocol::ToolResult::json(
            serde_json::json!({
                "summary": "Review finding:\nsecond finding",
                "model_requests": 5,
                "usage": [{"input_tokens": 12, "output_tokens": 7}]
            })
            .to_string(),
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let review = crate::ReviewView {
            turn_id: TurnId::new("transcript-review-turn").unwrap(),
            workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
            target: "worktree".to_owned(),
            task: "synthesized task must stay out of the default transcript".to_owned(),
            scope: "worktree".to_owned(),
            resolved_base: Some("abc123".to_owned()),
            resolved_head: None,
            branch: None,
            selected_paths: vec!["src/lib.rs".to_owned()],
            child_session_id: codepursuit_protocol::SessionId::new("transcript-review-child")
                .unwrap(),
            provider: "fixture".to_owned(),
            model: "fixture-model".to_owned(),
            state: crate::ReviewStateView::Completed,
            result: Some(result),
        };
        let item = ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Review(Box::new(review)),
        };
        let block = project_block((0, &item));
        let rendered = block_layout(&block.content, &snapshot(&[]), 80, false)
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Review finding:"), "{rendered}");
        assert!(rendered.contains("scope"), "{rendered}");
        assert!(
            rendered.contains("workspace=review-test-root"),
            "{rendered}"
        );
        assert!(rendered.contains("transcript-review-child"), "{rendered}");
        assert!(rendered.contains("requests"), "{rendered}");
        assert!(rendered.contains("input 12"), "{rendered}");
        assert!(
            !rendered.contains("Context compacted · 0 durable entries"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("synthesized task must stay out"),
            "{rendered}"
        );
    }

    #[test]
    fn numbered_review_lines_stay_separate_in_compact_and_expanded_views() {
        let initial = "Opening words\ncontinue here.\n\
                       [F1] refund [src/a.rs](src/a.rs#L2)\n\
                       [F2] threshold wrong\n\
                       Closing words\ncontinue here.\n\n\
                       ```text\n[F7] code first\n[F8] code next\n```";
        let recheck = "[F2 still present] threshold wrong\n\
                       [F1 resolved] refund fixed";
        let crlf = "- context\r\n\r\n[F1] first\r\n[F2] second";
        let crlf_with_code = "审查说明\r\n\r\n\
                              [F1] 检查 [src/a.rs](src/a.rs#L2)\r\n\
                              [F2 unverified] 需要验证\r\n\r\n\
                              ```text\r\n[F7] code first\r\n[F8] code next\r\n```";
        for (summary, first, second) in [
            (initial, "[F1]", "[F2]"),
            (recheck, "[F2 still present]", "[F1 resolved]"),
            (crlf, "[F1]", "[F2]"),
            (crlf_with_code, "[F1]", "[F2 unverified]"),
        ] {
            let item = ProductViewItem {
                ledger_index: 55,
                updated_at: 55,
                content: ProductViewContent::Review(Box::new(crate::ReviewView {
                    turn_id: TurnId::new("numbered-review-turn").unwrap(),
                    workspace_id: codepursuit_protocol::WorkspaceId::new("root").unwrap(),
                    target: "worktree".to_owned(),
                    task: "review changes".to_owned(),
                    scope: "worktree".to_owned(),
                    resolved_base: None,
                    resolved_head: None,
                    branch: None,
                    selected_paths: vec!["src/a.rs".to_owned()],
                    child_session_id: codepursuit_protocol::SessionId::new("review-child").unwrap(),
                    provider: "fixture".to_owned(),
                    model: "fixture-model".to_owned(),
                    state: crate::ReviewStateView::Completed,
                    result: Some(
                        codepursuit_protocol::ToolResult::json(
                            serde_json::json!({"summary": summary}).to_string(),
                            ToolResultSensitivity::Workspace,
                            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
                        )
                        .unwrap(),
                    ),
                })),
            };
            for width in [32, 52, 80] {
                for expanded in [false, true] {
                    let mut snapshot = snapshot(&[]);
                    let view = std::sync::Arc::make_mut(&mut snapshot.view);
                    view.items = vec![item.clone()];
                    view.cursor = codepursuit_protocol::EventSequence(1);
                    if expanded {
                        snapshot.expanded_ids.insert(55);
                    }
                    let mut cache = TranscriptCache::default();
                    cache.sync(&snapshot.view);
                    let mut terminal =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 80))
                            .unwrap();
                    terminal
                        .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                        .unwrap();
                    let rows = terminal
                        .backend()
                        .buffer()
                        .content()
                        .chunks(width as usize)
                        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                        .collect::<Vec<_>>();
                    let first_row = rows.iter().position(|row| row.contains(first)).unwrap();
                    let second_row = rows.iter().position(|row| row.contains(second)).unwrap();
                    assert!(
                        first_row < second_row,
                        "width={width} expanded={expanded} {rows:?}"
                    );
                    assert!(rows[first_row].trim_start().starts_with(first), "{rows:?}");
                    assert!(
                        rows[second_row].trim_start().starts_with(second),
                        "{rows:?}"
                    );

                    if summary == initial || summary == crlf_with_code {
                        let first_code = rows
                            .iter()
                            .position(|row| row.contains("[F7] code first"))
                            .unwrap();
                        let second_code = rows
                            .iter()
                            .position(|row| row.contains("[F8] code next"))
                            .unwrap();
                        assert_eq!(second_code, first_code + 1, "{rows:?}");
                        let link = cache
                            .visible_links()
                            .iter()
                            .find(|link| link.target.as_ref() == "src/a.rs#L2");
                        assert!(link.is_some(), "width={width} expanded={expanded} {rows:?}");
                        if summary == initial && width == 80 {
                            assert!(
                                rows.iter()
                                    .any(|row| row.contains("Opening words continue here.")),
                                "{rows:?}"
                            );
                            assert!(
                                rows.iter()
                                    .any(|row| row.contains("Closing words continue here.")),
                                "{rows:?}"
                            );
                        }
                    }
                    let ProductViewContent::Review(review) = &snapshot.view.items[0].content else {
                        unreachable!();
                    };
                    let raw: serde_json::Value =
                        serde_json::from_str(review.result.as_ref().unwrap().content().as_str())
                            .unwrap();
                    assert_eq!(raw["summary"].as_str(), Some(summary));
                }
            }
        }
    }

    #[test]
    fn review_display_leaves_ordinary_markdown_links_in_prose() {
        for (link, target) in [
            ("[F1 help](docs/help.md)", "docs/help.md"),
            ("[F1](docs/f1.md)", "docs/f1.md"),
        ] {
            let summary = format!("See\n{link}\nfor instructions.");
            let lines = markdown::render_linked(&review_markdown(&summary), 80);
            let rows = lines
                .iter()
                .map(|row| row.line.to_string())
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 1, "{summary:?}: {rows:?}");
            assert!(rows[0].contains("See ") && rows[0].contains(" for instructions."));
            assert!(
                lines[0]
                    .links
                    .iter()
                    .any(|link| link.target.as_ref() == target)
            );
        }
    }

    #[test]
    fn expanded_review_keeps_control_characters_escaped() {
        let summary =
            "- context\r\n\r\n[F1] first \u{1b}[31m\r\n[F2 resolved] second\rstandalone\0";
        let mut links = Vec::new();
        let lines = review_lines(
            crate::ReviewStateView::Completed,
            "root",
            "worktree",
            false,
            false,
            "worktree",
            "none",
            "src/a.rs",
            "review-child",
            "fixture/model",
            "1",
            "unavailable",
            summary,
            None,
            80,
            &mut links,
        );
        let rendered = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for escaped in ["\\u{001B}", "\\r", "\\u{0000}"] {
            assert!(rendered.contains(escaped), "{rendered:?}");
        }
        assert!(!rendered.contains(['\u{1b}', '\r', '\0']), "{rendered:?}");
    }

    #[test]
    fn numbered_lines_in_assistant_prose_keep_markdown_soft_breaks() {
        let content = TranscriptBlockContent::Assistant {
            text: "Opening words\n[F1] first\n[F2] second".to_owned(),
        };
        let layout = block_layout(&content, &snapshot(&[]), 80, false);
        let rows = layout.lines.iter().map(Line::to_string).collect::<Vec<_>>();
        assert!(
            rows.iter()
                .any(|row| row.contains("Opening words [F1] first [F2] second")),
            "{rows:?}"
        );
    }

    #[test]
    fn verification_timeout_has_no_test_conclusion_and_does_not_crash_rendering() {
        let mut tool = tool();
        tool.operation = crate::VERIFICATION_RUN_OPERATION.to_owned();
        tool.state = ToolViewState::TimedOut;
        tool.outcome = Some(CanonicalToolOutcome::Effect(codepursuit_protocol::EffectToolOutcome {
            effect_id: tool.effects[0].effect_id.clone(),
            outcome: codepursuit_protocol::EffectOutcome::TimedOut,
            result: Some(codepursuit_protocol::ToolResult::json(
                r#"{"schema_version":1,"operation":"verification.run","basis":"exit_status","conclusion":null,"termination":"timed_out","exit_code":null}"#,
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
            ).unwrap()),
        }));
        let summary = verification_summary(&tool).unwrap();
        assert_eq!(summary.conclusion, "no conclusion (timed_out)");
        assert_eq!(summary.exit, "none");
    }

    #[test]
    fn local_rewind_has_its_own_activity_label() {
        let mut tool = tool();
        tool.principal_kind = crate::ToolPrincipalKindView::Builtin;
        tool.principal_id = codepursuit_core::LOCAL_REWIND_PRINCIPAL_ID.to_owned();
        tool.operation = codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1.to_owned();
        tool.arguments = format!(
            "skein-managed-mutation-intent-v1|{}:{}|{}:{}|{}:{}",
            "rewind-mutation".len(),
            "rewind-mutation",
            "workspace-1".len(),
            "workspace-1",
            "src/lib.rs".len(),
            "src/lib.rs"
        );
        tool.resources = vec!["workspace:workspace-1".to_owned()];
        assert_eq!(operation_label(&tool), "Rewind");
        assert_eq!(tool_subject(&tool), "workspace-1:src/lib.rs");
    }

    #[test]
    fn tool_summary_surfaces_command_and_failure_state() {
        let mut tool = tool();
        tool.operation = crate::PROCESS_RUN_OPERATION.to_owned();
        tool.arguments = r#"{"argv":["cargo","test"],"cwd":"."}"#.to_owned();
        tool.state = ToolViewState::Failed;
        assert_eq!(operation_label(&tool), "Run");
        assert_eq!(tool_subject(&tool), "cargo test");
        let (symbol, status_style) = tool_state_symbol(tool.state);
        assert_eq!(symbol, "✗");
        assert_eq!(status_style.fg, Some(ratatui::style::Color::Red));
    }

    #[test]
    fn background_launch_preview_does_not_require_a_terminal_exit() {
        let mut tool = tool();
        tool.operation = crate::PROCESS_RUN_OPERATION.to_owned();
        tool.arguments =
            r#"{"argv":["/bin/sh","watcher.sh"],"background":true,"timeout_ms":30000}"#.to_owned();
        tool.state = ToolViewState::Succeeded;
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::json(
                        r#"{"schema_version":1,"operation":"process.run","task_id":"task-transcript-render","state":"running","ready":true,"sandbox":"strong","filesystem":"workspace_read_write","network":"denied","timeout_ms":30000,"mutation_coverage":"unmanaged"}"#,
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));
        assert_eq!(
            crate::tool_output::preview(&tool),
            ["background task task-transcript-render · running"]
        );
    }

    fn background_verification(
        state: ToolViewState,
        outcome: codepursuit_protocol::EffectOutcome,
        json: serde_json::Value,
        sensitivity: ToolResultSensitivity,
    ) -> ToolView {
        let mut tool = tool();
        tool.operation = crate::VERIFICATION_RUN_OPERATION.to_owned();
        tool.arguments = r#"{"argv":["cargo","test"],"background":true}"#.to_owned();
        tool.state = state;
        let result = codepursuit_protocol::ToolResult::json(
            json.to_string(),
            sensitivity,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome,
                result: Some(result),
            },
        ));
        tool
    }

    #[test]
    fn folded_failed_check_keeps_exit_and_diagnostic_readable() {
        let mut check = background_verification(
            ToolViewState::Failed,
            codepursuit_protocol::EffectOutcome::Failed,
            serde_json::json!({
                "schema_version": 1, "operation": "verification.run", "basis": "exit_status",
                "conclusion": "failed", "termination": "exited", "exit_code": 7,
                "stdout_omitted_bytes": 0, "stderr_omitted_bytes": 0,
                "stdout": "", "stderr": "expected line rounding"
            }),
            ToolResultSensitivity::Workspace,
        );
        check.arguments = r#"{"argv":["sh","check.sh"]}"#.to_owned();
        let item = ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(check)),
        };
        let folded = folded_activity_layout(&[project_block((0, &item))], 40);
        let summary = folded.lines[0].to_string();
        assert!(
            summary.contains("✗ failed · exit 7 · sh check.sh"),
            "{summary}"
        );
        let diagnostic = &folded.lines[1];
        assert!(diagnostic.to_string().contains("expected line rounding"));
        assert_eq!(diagnostic.spans[0].style.fg, style::body().fg);
    }

    #[test]
    fn folded_edit_keeps_the_rerun_command_and_exit_visible() {
        let mut check = background_verification(
            ToolViewState::Succeeded,
            codepursuit_protocol::EffectOutcome::Applied,
            serde_json::json!({
                "schema_version": 1, "operation": "verification.run", "basis": "exit_status",
                "conclusion": "passed", "termination": "exited", "exit_code": 0
            }),
            ToolResultSensitivity::Workspace,
        );
        check.arguments = r#"{"argv":["python3","test_calculator.py"]}"#.to_owned();
        let edit = transcript_tool(
            1,
            &check.turn_id,
            &check.attempt_id,
            codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1,
            "calculator.py",
            ToolViewState::Succeeded,
        );
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![
            edit,
            ProductViewItem {
                ledger_index: 2,
                updated_at: 2,
                content: ProductViewContent::Tool(Box::new(check)),
            },
        ];
        view.cursor = codepursuit_protocol::EventSequence(2);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let groups = activity_groups(&cache.blocks, false);
        let last = groups.last().unwrap().clone();
        let summary = folded_activity_layout(&cache.blocks[last], 80).lines[0].to_string();
        assert!(
            summary.contains("passed · exit 0 · python3 test_calculator.py"),
            "{summary}"
        );
    }

    #[test]
    fn background_verification_keeps_launch_visible_in_folded_and_expanded_transcript() {
        let launch = background_verification(
            ToolViewState::Succeeded,
            codepursuit_protocol::EffectOutcome::Applied,
            serde_json::json!({
                "schema_version": 1, "operation": "verification.run", "task_id": "task-check",
                "state": "running", "ready": true, "timeout_ms": 30000
            }),
            ToolResultSensitivity::Workspace,
        );
        assert!(verification_summary(&launch).is_none());
        let neighbor = transcript_tool(
            2,
            &launch.turn_id,
            &launch.attempt_id,
            crate::WORKSPACE_READ_OPERATION,
            "README.md",
            ToolViewState::Succeeded,
        );
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![
            ProductViewItem {
                ledger_index: 1,
                updated_at: 1,
                content: ProductViewContent::Tool(Box::new(launch)),
            },
            neighbor,
        ];
        view.cursor = codepursuit_protocol::EventSequence(2);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        for (expanded, label) in [
            (false, "Started verification cargo test"),
            (true, "launch accepted"),
        ] {
            snapshot.expanded_activity = expanded;
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(text.contains(label), "{text}");
            assert!(
                text.contains("background task task-check · running at launch"),
                "{text}"
            );
            assert!(
                !text.contains("Verified") && !text.contains("passed") && !text.contains("exit "),
                "{text}"
            );
        }
    }

    #[test]
    fn background_verification_preview_preserves_failure_reason_unknown_and_redaction() {
        use codepursuit_protocol::EffectOutcome;
        use serde_json::json;
        for (state, outcome, result, sensitivity, expected) in [
            (
                ToolViewState::Failed,
                EffectOutcome::Failed,
                json!({"task_id":"task-check","state":"failed","ready":false,"termination":"not_started",
                    "exit_code":null,"error":"start_failed","detail":"cwd is missing"}),
                ToolResultSensitivity::Workspace,
                vec![
                    "background task task-check · failed at launch",
                    "error: start_failed",
                    "detail: cwd is missing",
                ],
            ),
            (
                ToolViewState::Failed,
                EffectOutcome::Failed,
                json!({"state":"failed","ready":false,"termination":"not_started","exit_code":null,
                    "stdout":"","stderr":"","stdout_omitted_bytes":0,"stderr_omitted_bytes":0,
                    "error":"background_task_capacity","detail":"this Session already has the maximum of 4 live background tasks"}),
                ToolResultSensitivity::Workspace,
                vec![
                    "background launch · failed",
                    "error: background_task_capacity",
                    "detail: this Session already has the maximum of 4 live background tasks",
                ],
            ),
            (
                ToolViewState::OutcomeUnknown,
                EffectOutcome::OutcomeUnknown,
                json!({"state":"outcome_unknown"}),
                ToolResultSensitivity::Workspace,
                vec!["background launch · outcome_unknown"],
            ),
            (
                ToolViewState::Failed,
                EffectOutcome::Failed,
                json!({"task_id":"private-task","state":"failed","error":"private diagnostic"}),
                ToolResultSensitivity::Sensitive,
                vec!["Sensitive output withheld"],
            ),
        ] {
            let tool = background_verification(state, outcome, result, sensitivity);
            assert!(verification_summary(&tool).is_none());
            assert_eq!(crate::tool_output::preview(&tool), expected);
        }
    }

    #[test]
    fn plan_activity_identifies_progress_instead_of_an_anonymous_tool() {
        let mut tool = tool();
        tool.operation = codepursuit_core::TASK_PLAN_OPERATION.to_owned();
        tool.arguments = serde_json::json!({"schema_version":1,"explanation":null,"steps":[
            {"description":"Implement the change","status":"completed"},
            {"description":"Run checks","status":"in_progress"}
        ]})
        .to_string();
        assert_eq!(operation_label(&tool), "Plan");
        assert_eq!(tool_subject(&tool), "1/2 steps");
    }

    #[test]
    fn completed_plan_summary_says_complete_at_its_tool_position() {
        let mut tool = tool();
        tool.operation = codepursuit_core::TASK_PLAN_OPERATION.to_owned();
        tool.state = ToolViewState::Succeeded;
        tool.arguments = serde_json::json!({
            "schema_version": 1,
            "explanation": null,
            "steps": [
                {"description": "Implement the change", "status": "completed"},
                {"description": "Run checks", "status": "completed"}
            ]
        })
        .to_string();
        let text = task_plan_lines(&tool, 80)
            .first()
            .map(Line::to_string)
            .unwrap_or_default();
        assert!(text.contains("2/2"), "{text}");
        assert!(text.contains("complete"), "{text}");
        assert!(!text.contains("pending"), "{text}");
    }

    #[test]
    fn folded_plan_updates_remain_ordered_at_their_tool_position() {
        let mut snapshot = snapshot(&[]);
        let turn = TurnId::new("plan-history-turn").unwrap();
        let attempt = ModelAttemptId::new("plan-history-attempt").unwrap();
        let mut pending = transcript_tool(
            1,
            &turn,
            &attempt,
            codepursuit_core::TASK_PLAN_OPERATION,
            "plan",
            ToolViewState::Succeeded,
        );
        let ProductViewContent::Tool(tool) = &mut pending.content else {
            unreachable!()
        };
        tool.arguments = serde_json::json!({
            "schema_version": 1,
            "explanation": null,
            "steps": [{"description": "old pending", "status": "pending"}]
        })
        .to_string();
        let mut completed = transcript_tool(
            2,
            &turn,
            &attempt,
            codepursuit_core::TASK_PLAN_OPERATION,
            "plan",
            ToolViewState::Succeeded,
        );
        let ProductViewContent::Tool(tool) = &mut completed.content else {
            unreachable!()
        };
        tool.arguments = serde_json::json!({
            "schema_version": 1,
            "explanation": null,
            "steps": [{"description": "new completed", "status": "completed"}]
        })
        .to_string();
        let before = transcript_tool(
            0,
            &turn,
            &attempt,
            crate::WORKSPACE_READ_OPERATION,
            "README.md",
            ToolViewState::Succeeded,
        );
        let after = transcript_tool(
            3,
            &turn,
            &attempt,
            crate::PROCESS_RUN_OPERATION,
            "cargo test",
            ToolViewState::Succeeded,
        );
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![before, pending, completed, after];
        view.cursor = codepursuit_protocol::EventSequence(4);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let groups = activity_groups(&cache.blocks, false);
        assert_eq!(groups, vec![0..1, 1..3, 3..4]);
        let folded = folded_activity_layout(&cache.blocks[groups[1].clone()], 80);
        let folded_text = folded
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(folded_text.contains("Plan 1/1 · complete"), "{folded_text}");
        assert!(!folded_text.contains("old pending"), "{folded_text}");

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let collapsed: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            collapsed.find("Read README.md") < collapsed.find("Plan 1/1 · complete"),
            "{collapsed}"
        );
        assert!(
            collapsed.find("Plan 1/1 · complete") < collapsed.find("Ran cargo test"),
            "{collapsed}"
        );

        snapshot.expanded_activity = true;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let expanded: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(expanded.contains("old pending"), "{expanded}");
        assert!(expanded.contains("new completed"), "{expanded}");
    }

    #[test]
    fn default_folded_search_card_warns_when_scan_is_incomplete() {
        let turn = TurnId::new("partial-search-turn").unwrap();
        let attempt = ModelAttemptId::new("partial-search-attempt").unwrap();
        let mut item = transcript_tool(
            1,
            &turn,
            &attempt,
            crate::WORKSPACE_SEARCH_OPERATION,
            "needle",
            ToolViewState::Succeeded,
        );
        let ProductViewContent::Tool(tool) = &mut item.content else {
            unreachable!();
        };
        tool.arguments = r#"{"schema_version":1,"pattern":"needle","path":null,"include":null,"workspace_id":"primary"}"#.to_owned();
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::text(
                        concat!(
                            "workspace_id: primary\n",
                            "operation: workspace.search\n",
                            "operation_access: read_only\n",
                            "scan_complete: false\n",
                            "overlong_lines_skipped: 1\n",
                            "overlong_line_files_affected: 1\n",
                            "maximum_line_bytes: 65536\n",
                            "omitted_lines_unlisted: 0\n",
                            "omitted_line: src/minified.js:2\n",
                            "binary_files_detected: 0\n",
                            "output_truncated: false\n",
                            "output_omitted_bytes: 0\n\n",
                            "results:\n",
                            "src/minified.js:1:needle before long line\n",
                            "src/minified.js:3:needle after long line\n",
                        ),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));

        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(item);
        view.cursor = codepursuit_protocol::EventSequence(1);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let groups = activity_groups(&cache.blocks, false);
        assert_eq!(groups, vec![0..1]);
        let folded = folded_activity_layout(&cache.blocks[groups[0].clone()], 100);
        let folded_text = folded
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(folded_text.contains("Search incomplete"), "{folded_text}");
        assert!(folded_text.contains("Skipped 1 line(s)"), "{folded_text}");
        assert!(
            folded_text.contains("scanning continued after skipped lines"),
            "{folded_text}"
        );
        assert!(
            folded_text.contains("omitted_line: src/minified.js:2"),
            "{folded_text}"
        );
        assert!(!folded_text.contains("✗"), "{folded_text}");

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let collapsed: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(collapsed.contains("Search incomplete"), "{collapsed}");
        assert!(
            collapsed.contains("omitted_line: src/minified.js:2"),
            "{collapsed}"
        );

        let mut reference = transcript_tool(
            2,
            &turn,
            &attempt,
            crate::tools::REFERENCE_SEARCH_OPERATION,
            ".",
            ToolViewState::Succeeded,
        );
        let ProductViewContent::Tool(tool) = &mut reference.content else {
            unreachable!();
        };
        tool.arguments = r#"{"schema_version":1,"reference":"shared","pattern":"needle","path":null,"include":null}"#.to_owned();
        tool.resources = vec![format!(
            "reference:shared:sha256:{}:.:search",
            "0".repeat(64)
        )];
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::text(
                        concat!(
                            "reference: shared\n",
                            "path: .\n",
                            "operation: reference.search\n",
                            "operation_access: read_only\n",
                            "scan_complete: false\n",
                            "overlong_lines_skipped: 1\n",
                            "overlong_line_files_affected: 1\n",
                            "maximum_line_bytes: 65536\n",
                            "omitted_lines_unlisted: 0\n",
                            "omitted_line: generated.js:2\n",
                            "binary_files_detected: 0\n",
                            "output_truncated: false\n",
                            "output_omitted_bytes: 0\n\n",
                            "results:\n",
                            "generated.js:3:needle after long line\n",
                        ),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));
        let reference_block = project_block((1, &reference));
        let reference_folded = folded_activity_layout(&[reference_block], 100);
        let reference_text = reference_folded
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            reference_text.contains("Search incomplete"),
            "{reference_text}"
        );
        assert!(
            reference_text.contains("scanning continued after skipped lines"),
            "{reference_text}"
        );
        assert!(
            reference_text.contains("omitted_line: generated.js:2"),
            "{reference_text}"
        );

        let mut failed = transcript_tool(
            2,
            &turn,
            &attempt,
            crate::WORKSPACE_SEARCH_OPERATION,
            "needle",
            ToolViewState::Failed,
        );
        let ProductViewContent::Tool(tool) = &mut failed.content else {
            unreachable!();
        };
        tool.arguments = r#"{"schema_version":1,"pattern":"needle"}"#.to_owned();
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Failed,
                result: Some(
                    codepursuit_protocol::ToolResult::text(
                        concat!(
                            "operation: workspace.search\n",
                            "operation_access: read_only\n",
                            "scan_complete: false\n\n",
                            "results:\n",
                            "error: previous search failure\n",
                        ),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));
        let failed_block = project_block((1, &failed));
        let failed_folded = folded_activity_layout(&[failed_block], 100);
        let failed_text = failed_folded
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            failed_text.contains("previous search failure"),
            "{failed_text}"
        );
        let failed_label = tool_state_label(ToolViewState::Failed);
        assert!(failed_text.contains(failed_label), "{failed_text}");

        let mut denied = transcript_tool(
            3,
            &turn,
            &attempt,
            crate::WORKSPACE_SEARCH_OPERATION,
            "needle",
            ToolViewState::Denied,
        );
        let ProductViewContent::Tool(tool) = &mut denied.content else {
            unreachable!();
        };
        tool.arguments = r#"{"schema_version":1,"pattern":"needle"}"#.to_owned();
        let denied_block = project_block((2, &denied));
        let denied_folded = folded_activity_layout(&[denied_block], 100);
        let denied_text = denied_folded
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let denied_label = tool_state_label(ToolViewState::Denied);
        assert!(denied_text.contains(denied_label), "{denied_text}");
    }

    #[test]
    fn hook_activity_shows_the_check_command_and_stderr() {
        let mut tool = tool();
        tool.operation = "hook.after_edit.v1".to_owned();
        tool.principal_kind = crate::ToolPrincipalKindView::Hook;
        tool.principal_id = "lint".to_owned();
        tool.arguments = serde_json::json!({"command":["python3", "check.py"]}).to_string();
        assert_eq!(operation_label(&tool), "Check");
        assert_eq!(tool_subject(&tool), "lint · python3 check.py");
        tool.state = ToolViewState::Failed;
        tool.outcome = Some(CanonicalToolOutcome::Effect(codepursuit_protocol::EffectToolOutcome {
            effect_id: tool.effects[0].effect_id.clone(),
            outcome: codepursuit_protocol::EffectOutcome::Failed,
            result: Some(codepursuit_protocol::ToolResult::json(
                serde_json::json!({"exit_code":1,"termination":"exited","stdout":"","stderr":"answer.py:2: expected return 42","stdout_omitted_bytes":0,"stderr_omitted_bytes":0}).to_string(),
                ToolResultSensitivity::Workspace,
                codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
            ).unwrap()),
        }));
        assert_eq!(
            crate::tool_output::preview(&tool),
            ["exit 1", "stderr: answer.py:2: expected return 42"]
        );
    }

    #[test]
    fn failed_read_only_text_keeps_error_head_and_usage_tail() {
        let mut tool = tool();
        tool.operation = crate::GIT_DIFF_OPERATION.to_owned();
        tool.arguments = r#"{"schema_version":1,"staged":false,"path":null}"#.to_owned();
        tool.state = ToolViewState::Failed;
        let result = codepursuit_protocol::ToolResult::text(
            concat!(
                "operation: git.diff\n",
                "operation_access: read_only\n",
                "termination: exited\n",
                "exit_code: Some(129)\n",
                "stdout_truncated: false\n",
                "stdout_omitted_bytes: 0\n",
                "stderr_truncated: false\n",
                "stderr_omitted_bytes: 0\n\n",
                "stdout:\n\n\n",
                "stderr:\n",
                "warning: Not a git repository. Use --no-index to compare two paths outside a working tree\n",
                "usage: git diff --no-index [<options>] <path> <path>\n",
                "\nDiff output format options\n",
                "    --diff-filter [(A|C|D|R|T|U|X|B)...[*]]\n",
                "    --output <file>       output to a specific file\n",
            ),
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Failed,
                result: Some(result),
            },
        ));

        assert_eq!(
            crate::tool_output::preview(&tool),
            vec![
                "stderr: warning: Not a git repository. Use --no-index to compare two paths outside a working tree",
                "stderr: … middle captured output omitted",
                "stderr:     --diff-filter [(A|C|D|R|T|U|X|B)...[*]]",
                "stderr:     --output <file>       output to a specific file",
            ]
        );

        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(tool)),
        });
        view.cursor = codepursuit_protocol::EventSequence(1);
        snapshot.expanded_activity = true;
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            rendered.contains("warning: Not a git repository"),
            "{rendered}"
        );
        assert!(rendered.contains("--output <file>"), "{rendered}");
        let rows = &cache.blocks[0].layout.as_ref().unwrap().lines;
        assert!(
            rows.len() <= 9,
            "failure preview exceeded the existing row budget"
        );
    }

    #[test]
    fn research_activity_shows_task_and_bounded_result_summary() {
        let mut tool = tool();
        tool.operation = "agent.research".to_owned();
        tool.principal_kind = crate::ToolPrincipalKindView::RuntimeSubagent;
        tool.arguments = serde_json::json!({
            "schema_version": 1,
            "task": "trace the read-only session lifecycle"
        })
        .to_string();
        assert_eq!(operation_label(&tool), "Research");
        assert_eq!(tool_subject(&tool), "trace the read-only session lifecycle");

        let summary = "first finding\nsecond finding\nfinal finding";
        tool.state = ToolViewState::Succeeded;
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::json(
                        serde_json::json!({
                            "schema_version": 1,
                            "session_id": format!("research-{}", "0".repeat(64)),
                            "summary": summary,
                            "model_requests": 2,
                            "tool_calls": 3,
                            "usage": [],
                        })
                        .to_string(),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            },
        ));
        assert_eq!(
            crate::tool_output::preview(&tool),
            vec![
                "first finding".to_owned(),
                "second finding".to_owned(),
                "final finding".to_owned()
            ]
        );

        if let Some(CanonicalToolOutcome::Effect(effect)) = tool.outcome.as_mut() {
            effect.outcome = codepursuit_protocol::EffectOutcome::Failed;
        }
        tool.state = ToolViewState::Failed;
        assert!(
            crate::tool_output::preview(&tool)
                .iter()
                .any(|line| line == "final finding")
        );
    }

    #[test]
    fn folded_child_observations_keep_failures_and_guidance_visible() {
        use ToolResultSensitivity::{Sensitive, Workspace};
        use codepursuit_protocol::{
            EffectOutcome, EffectToolOutcome, ToolResult, ToolResultInjectionBoundary,
        };

        let mut snapshot = snapshot(&[]);
        let view = Arc::make_mut(&mut snapshot.view);
        for (index, (operation, result, sensitivity)) in [
            ("agent.research.wait", r#"{"state":"completed"}"#, Workspace),
            (
                "agent.research.wait",
                r#"{"state":"failed","summary":"private report"}"#,
                Workspace,
            ),
            (
                "agent.coding.steer",
                r#"{"delivery":"queued","durable":false}"#,
                Workspace,
            ),
            (
                "agent.coding.status",
                r#"{"state":"completed","guidance":{"delivery":"accepted","durable":true}}"#,
                Workspace,
            ),
            ("agent.coding.wait", r#"{"state":"failed"}"#, Workspace),
            ("agent.coding.status", r#"{"state":"cancelled"}"#, Sensitive),
            (
                "agent.research.status",
                r#"{"summary":"private report"}"#,
                Workspace,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut child = tool();
            child.operation = operation.to_owned();
            child.principal_kind = ToolPrincipalKindView::RuntimeSubagent;
            child.principal_id = if operation.starts_with("agent.research.") {
                "research"
            } else {
                "coding"
            }
            .to_owned();
            child.arguments = serde_json::json!({"task_id": format!("task-{index}")}).to_string();
            child.state = ToolViewState::Succeeded;
            child.outcome = Some(CanonicalToolOutcome::Effect(EffectToolOutcome {
                effect_id: child.effects[0].effect_id.clone(),
                outcome: EffectOutcome::Applied,
                result: Some(
                    ToolResult::json(
                        result,
                        sensitivity,
                        ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            }));
            view.items.push(ProductViewItem {
                ledger_index: index as u64 + 1,
                updated_at: index as u64 + 1,
                content: ProductViewContent::Tool(Box::new(child)),
            });
        }
        view.cursor = codepursuit_protocol::EventSequence(7);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        for expanded in [false, true] {
            snapshot.expanded_activity = expanded;
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            for expected in [
                "Research task completed",
                "Research task failed",
                "Guidance queued",
                "Guidance accepted",
                "Coding task failed",
                "task-5",
                "task-6",
            ] {
                assert!(text.contains(expected), "{text}");
            }
            assert!(
                !text.contains("private report") && !text.contains("cancelled"),
                "{text}"
            );
        }
    }

    #[test]
    fn goal_report_activity_uses_a_specific_label_and_compact_status_subject() {
        let mut tool = tool();
        tool.operation = codepursuit_core::GOAL_REPORT_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "schema_version": 1,
            "status": "complete",
            "reason": "all requested checks passed"
        })
        .to_string();
        assert_eq!(operation_label(&tool), "Goal report");
        assert_eq!(tool_subject(&tool), "complete");
    }

    #[test]
    fn workspace_subjects_keep_the_query_and_scope_visible() {
        let mut tool = tool();
        tool.operation = crate::WORKSPACE_LIST_OPERATION.to_owned();
        tool.arguments = r#"{"schema_version":1,"path":"src"}"#.to_owned();
        assert_eq!(operation_label(&tool), "List");
        assert_eq!(tool_subject(&tool), "src");

        tool.operation = crate::WORKSPACE_GLOB_OPERATION.to_owned();
        tool.arguments = r#"{"schema_version":1,"pattern":"*.rs","path":"src"}"#.to_owned();
        assert_eq!(operation_label(&tool), "Glob");
        assert_eq!(tool_subject(&tool), "*.rs in src");

        tool.operation = crate::WORKSPACE_SEARCH_OPERATION.to_owned();
        tool.arguments =
            r#"{"schema_version":1,"pattern":"TODO","path":"src","include":"*.rs"}"#.to_owned();
        assert_eq!(operation_label(&tool), "Search");
        assert_eq!(tool_subject(&tool), "TODO in src (include *.rs)");
    }

    #[test]
    fn git_subjects_show_scope_and_optional_path_without_resource_metadata() {
        let mut tool = tool();
        tool.operation = crate::GIT_STATUS_OPERATION.to_owned();
        tool.arguments = r#"{"schema_version":1}"#.to_owned();
        tool.resources = vec![
            "git:transcript-workspace:.:status".to_owned(),
            "workspace:transcript-workspace:.:read".to_owned(),
        ];
        assert_eq!(operation_label(&tool), "Git status");
        assert_eq!(tool_subject(&tool), "workspace");

        tool.operation = crate::GIT_DIFF_OPERATION.to_owned();
        tool.arguments = r#"{"schema_version":1,"staged":false,"path":null}"#.to_owned();
        tool.resources = vec![
            "git:transcript-workspace:.:diff:working".to_owned(),
            "workspace:transcript-workspace:.:read".to_owned(),
        ];
        assert_eq!(operation_label(&tool), "Diff");
        assert_eq!(tool_subject(&tool), "unstaged");

        tool.arguments = r#"{"schema_version":1,"staged":false,"path":"src/lib.rs"}"#.to_owned();
        assert_eq!(tool_subject(&tool), "unstaged · src/lib.rs");

        tool.arguments = r#"{"schema_version":1,"staged":true,"path":"src/lib.rs"}"#.to_owned();
        tool.resources = vec![
            "git:transcript-workspace:.:diff:staged".to_owned(),
            "workspace:transcript-workspace:src/lib.rs:read".to_owned(),
        ];
        assert_eq!(tool_subject(&tool), "staged · src/lib.rs");
    }

    #[test]
    fn git_read_file_expanded_activity_shows_commit_and_continuation() {
        let mut tool = tool();
        let commit = "0123456789abcdef0123456789abcdef01234567";
        tool.operation = crate::GIT_READ_FILE_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "workspace_id": "primary", "path": "src/lib.rs", "commit": commit
        })
        .to_string();
        tool.state = ToolViewState::Succeeded;
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::text(
                        format!("workspace_id: primary\ncommit: {commit}\npath: src/lib.rs\nblob: 0123456789abcdef\nbyte_offset: 0\nreturned_bytes: 4\nsize_bytes: 8\nnext_byte: 4\n\nsource text\nnext_byte: 999"),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(tool)),
        });
        view.cursor = codepursuit_protocol::EventSequence(1);
        snapshot.expanded_activity = true;
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Read at commit"), "{rendered}");
        assert!(
            rendered.contains("primary:src/lib.rs @01234567"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Read continues · next byte 4"),
            "{rendered}"
        );
        assert!(!rendered.contains("next byte 999"), "{rendered}");
    }

    #[test]
    fn git_glob_preview_uses_the_real_builtin_page_and_preserves_errors() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let mut tool = tool();
        tool.operation = crate::GIT_GLOB_OPERATION.to_owned();
        tool.arguments = serde_json::json!({
            "workspace_id": "linked", "commit": commit, "pattern": "src/**/*.rs"
        })
        .to_string();
        tool.state = ToolViewState::Succeeded;
        tool.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: tool.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: None,
            },
        ));
        assert_eq!(operation_label(&tool), "Glob at commit");
        assert_eq!(tool_subject(&tool), "linked @01234567 · src/**/*.rs");
        assert!(crate::tool_output::preview(&tool).is_empty());

        let set_result = |tool: &mut ToolView, value: serde_json::Value, sensitivity| {
            let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
                unreachable!();
            };
            effect.result = Some(
                codepursuit_protocol::ToolResult::json(
                    value.to_string(),
                    sensitivity,
                    codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                )
                .unwrap(),
            );
        };
        set_result(
            &mut tool,
            serde_json::json!({
                "workspace_id": "linked", "commit": commit, "pattern": "src/**/*.rs",
                "paths": ["src/a.rs", "src/odd\nnext_offset: 999.rs"],
                "eof": false, "next_offset": 6
            }),
            ToolResultSensitivity::Workspace,
        );
        assert_eq!(
            crate::tool_output::preview(&tool),
            ["Matched 2 paths on this page · more available · next offset 6"]
        );
        for (paths, expected) in [
            (vec!["src/last.rs"], "Matched 1 path on this page · EOF"),
            (vec![], "Matched 0 paths on this page · EOF"),
        ] {
            set_result(
                &mut tool,
                serde_json::json!({
                    "workspace_id": "linked", "commit": commit, "pattern": "src/**/*.rs",
                    "paths": paths, "eof": true
                }),
                ToolResultSensitivity::Workspace,
            );
            assert_eq!(crate::tool_output::preview(&tool), [expected]);
        }
        set_result(
            &mut tool,
            serde_json::json!({"paths": ["secret"], "eof": true}),
            ToolResultSensitivity::Sensitive,
        );
        assert!(crate::tool_output::preview(&tool).is_empty());
        set_result(
            &mut tool,
            serde_json::json!({"error": "commit_unavailable"}),
            ToolResultSensitivity::Workspace,
        );
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            unreachable!();
        };
        effect.outcome = codepursuit_protocol::EffectOutcome::Failed;
        assert_eq!(crate::tool_output::preview(&tool), ["commit_unavailable"]);

        set_result(
            &mut tool,
            serde_json::json!({
                "workspace_id": "linked", "commit": commit, "pattern": "src/**/*.rs",
                "paths": ["src/a.rs"], "eof": true
            }),
            ToolResultSensitivity::Workspace,
        );
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            unreachable!();
        };
        effect.outcome = codepursuit_protocol::EffectOutcome::Applied;
        tool.principal_id = "another-builtin".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert!(crate::tool_output::preview(&tool).is_empty());
        tool.principal_kind = ToolPrincipalKindView::Mcp;
        tool.principal_id = "other/tool".to_owned();
        assert_eq!(operation_label(&tool), "Tool");
        assert!(crate::tool_output::preview(&tool).is_empty());
    }

    #[test]
    fn git_glob_activity_keeps_history_visible_in_folded_and_expanded_views() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let mut historical = tool();
        historical.operation = crate::GIT_GLOB_OPERATION.to_owned();
        historical.arguments = serde_json::json!({
            "workspace_id": "linked\u{001b}[2J", "commit": commit,
            "pattern": "src/\u{0007}*.rs", "offset": 4, "limit": 2
        })
        .to_string();
        historical.state = ToolViewState::Succeeded;
        historical.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: historical.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Applied,
                result: Some(
                    codepursuit_protocol::ToolResult::json(
                        serde_json::json!({
                            "workspace_id": "linked\u{001b}[2J", "commit": commit,
                            "pattern": "src/\u{0007}*.rs", "paths": ["src/a.rs", "src/b.rs"],
                            "eof": false, "next_offset": 6
                        })
                        .to_string(),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                    )
                    .unwrap(),
                ),
            },
        ));
        let mut live = tool();
        live.operation = crate::WORKSPACE_GLOB_OPERATION.to_owned();
        live.arguments = serde_json::json!({"pattern": "*.rs", "path": null}).to_string();
        live.state = ToolViewState::Succeeded;

        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        for (index, tool) in [live.clone(), historical, live].into_iter().enumerate() {
            view.items.push(ProductViewItem {
                ledger_index: index as u64 + 1,
                updated_at: index as u64 + 1,
                content: ProductViewContent::Tool(Box::new(tool)),
            });
        }
        view.cursor = codepursuit_protocol::EventSequence(3);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        assert_eq!(activity_groups(&cache.blocks, false), [0..1, 1..2, 2..3]);

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 16)).unwrap();
        for expanded in [false, true] {
            snapshot.expanded_activity = expanded;
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let rendered: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(rendered.contains("Glob at commit"), "{rendered}");
            assert!(
                rendered.contains("linked\\u{001B}[2J @01234567 · src/\\u{0007}*.rs"),
                "{rendered}"
            );
            assert!(rendered.contains("offset 4 · limit 2"), "{rendered}");
            assert!(
                rendered.contains("Matched 2 paths on this page · more available · next offset 6"),
                "{rendered}"
            );
            assert!(!rendered.contains('\u{001b}'), "{rendered}");
            assert!(!rendered.contains('\u{0007}'), "{rendered}");
        }
    }

    #[test]
    fn web_activity_keeps_each_preview_in_folded_and_expanded_views() {
        let document = crate::web_fetch::FetchedDocument {
            url: "https://example.com/unavailable".to_owned(),
            status: 200,
            mime: "text/plain".to_owned(),
            retrieved_at_unix_ms: 42,
            is_html: false,
            text: "page text".to_owned(),
        };
        let unavailable = document
            .render_preview(
                None,
                "source_available: false\nsource_error: \"disk full\"\n",
                false,
            )
            .unwrap();
        let read_page = |offset, body: &str, next: Option<u64>| {
            let header = serde_json::json!({
                "operation": "web.read", "source_url": "https://example.com/saved",
                "http_status": 200, "mime": "text/html", "retrieved_at_unix_ms": 42,
                "representation": "html_text", "content_version": format!("sha256:{}", "a".repeat(64)),
                "source_attempt_id": "original-attempt", "source_effect_id": "original-effect",
                "byte_offset": offset, "returned_bytes": body.len(), "size_bytes": 20,
                "next_byte": next, "eof": next.is_none(),
            });
            format!("{header}\n\n--- untrusted page text ---\n{body}")
        };
        let mut neighbor = tool();
        neighbor.state = ToolViewState::Succeeded;
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(neighbor.clone())),
        });
        for (index, (operation, arguments, content, outcome)) in [
            (
                crate::tools::WEB_FETCH_OPERATION,
                serde_json::json!({"url": "https://example.com/unavailable"}),
                unavailable,
                codepursuit_protocol::EffectOutcome::Applied,
            ),
            (
                crate::tools::WEB_READ_OPERATION,
                serde_json::json!({"attempt_id": "original-attempt", "effect_id": "original-effect", "byte_offset": 10, "byte_count": 8}),
                read_page(10, "中文", Some(16)),
                codepursuit_protocol::EffectOutcome::Applied,
            ),
            (
                crate::tools::WEB_READ_OPERATION,
                serde_json::json!({"attempt_id": "original-attempt", "effect_id": "original-effect", "byte_offset": 16, "byte_count": 8}),
                read_page(16, "🌐", None),
                codepursuit_protocol::EffectOutcome::Applied,
            ),
            (
                crate::tools::WEB_FETCH_OPERATION,
                serde_json::json!({"url": "https://example.com/redirect"}),
                "source_url: https://example.com/redirect\nhttp_status: 302\nmime: text/plain\nretrieved_at_unix_ms: 42\ntext_truncated: false\n\n--- untrusted page text ---\nRedirect not followed. Location: /moved".to_owned(),
                codepursuit_protocol::EffectOutcome::Applied,
            ),
            (
                crate::tools::WEB_READ_OPERATION,
                serde_json::json!({"attempt_id": "original-attempt", "effect_id": "original-effect", "byte_offset": 1}),
                serde_json::json!({"operation": "web.read", "error": "source_unavailable", "detail": "web source offset 1 is not a UTF-8 character boundary"}).to_string(),
                codepursuit_protocol::EffectOutcome::Failed,
            ),
        ].into_iter().enumerate() {
            let mut web = tool();
            web.operation = operation.to_owned();
            web.arguments = arguments.to_string();
            web.tool_call_id = ToolCallId::new(format!("web-call-{index}")).unwrap();
            web.effects[0].effect_id = EffectId::new(format!("web-effect-{index}")).unwrap();
            web.state = if outcome == codepursuit_protocol::EffectOutcome::Applied {
                ToolViewState::Succeeded
            } else {
                ToolViewState::Failed
            };
            web.outcome = Some(CanonicalToolOutcome::Effect(
                codepursuit_protocol::EffectToolOutcome {
                    effect_id: web.effects[0].effect_id.clone(),
                    outcome,
                    result: Some(codepursuit_protocol::ToolResult::text(
                        content,
                        ToolResultSensitivity::Public,
                        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
                    ).unwrap()),
                },
            ));
            view.items.push(ProductViewItem {
                ledger_index: index as u64 + 2,
                updated_at: index as u64 + 2,
                content: ProductViewContent::Tool(Box::new(web)),
            });
        }
        view.items.push(ProductViewItem {
            ledger_index: 7,
            updated_at: 7,
            content: ProductViewContent::Tool(Box::new(neighbor)),
        });
        view.cursor = codepursuit_protocol::EventSequence(7);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        assert_eq!(
            activity_groups(&cache.blocks, false),
            [0..1, 1..2, 2..3, 3..4, 4..5, 5..6, 6..7]
        );

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 48)).unwrap();
        for expanded in [false, true] {
            snapshot.expanded_activity = expanded;
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let rendered: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            let mut previous = 0;
            for expected in [
                "Fetched page · saved page unavailable",
                "disk full",
                "Bytes 10..16 of 20 · more available · next byte 16",
                "Bytes 16..20 of 20 · EOF",
                "Redirect not followed. Location: /moved",
                "source_unavailable",
                "web source offset 1 is not a UTF-8 character boundary",
            ] {
                let position = rendered
                    .find(expected)
                    .unwrap_or_else(|| panic!("missing {expected}: {rendered}"));
                assert!(position >= previous, "{rendered}");
                previous = position;
            }
        }
    }

    #[test]
    fn completed_command_keeps_its_error_visible_without_a_live_tail() {
        let mut snapshot = snapshot(&[]);
        let mut failed = tool();
        failed.operation = crate::PROCESS_RUN_OPERATION.to_owned();
        failed.arguments = serde_json::json!({
            "argv": ["cargo", "test", "a_long_integration_test_name_that_does_not_fit_the_activity_row"],
            "cwd": "."
        }).to_string();
        failed.state = ToolViewState::Failed;
        let result = codepursuit_protocol::ToolResult::json(
            serde_json::json!({
                "termination": "exited",
                "exit_code": 7,
                "stdout": format!("running tests {}\n", "中文编译诊断".repeat(60)),
                "stderr": "error: missing dependency\n",
                "stdout_omitted_bytes": 0,
                "stderr_omitted_bytes": 0,
            })
            .to_string(),
            ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
        )
        .unwrap();
        failed.outcome = Some(CanonicalToolOutcome::Effect(
            codepursuit_protocol::EffectToolOutcome {
                effect_id: failed.effects[0].effect_id.clone(),
                outcome: codepursuit_protocol::EffectOutcome::Failed,
                result: Some(result),
            },
        ));
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(failed)),
        });
        view.cursor = codepursuit_protocol::EventSequence(2);
        snapshot.expanded_activity = true;
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("missing dependency"), "{text}");
        assert!(text.contains("exit 7"), "{text}");
        assert!(text.contains("running tests"), "{text}");

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let rows = &cache.blocks[0].layout.as_ref().unwrap().lines;
        assert_eq!(rows.len(), 9, "one title and eight bounded preview rows");
        assert!(rows.iter().all(|line| line.width() <= 40));
        assert!(rows[0].to_string().contains('…'));
        assert!(rows[0].to_string().ends_with("failed"));
        let ProductViewContent::Tool(tool) = &snapshot.view.items[0].content else {
            unreachable!()
        };
        assert!(tool_arguments(tool).contains("a_long_integration_test_name"));
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("missing dependency"), "{text}");
        assert!(text.contains("    │ …"), "{text}");

        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        let ProductViewContent::Tool(tool) = &mut view.items[0].content else {
            unreachable!()
        };
        let Some(CanonicalToolOutcome::Effect(effect)) = &mut tool.outcome else {
            unreachable!()
        };
        effect.result = Some(
            codepursuit_protocol::ToolResult::text(
                "PRIVATE_ERROR_MUST_NOT_APPEAR",
                ToolResultSensitivity::Sensitive,
                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap(),
        );
        view.items[0].updated_at += 1;
        view.cursor = codepursuit_protocol::EventSequence(3);
        cache.sync(&snapshot.view);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Sensitive output withheld"), "{text}");
        assert!(!text.contains("PRIVATE_ERROR_MUST_NOT_APPEAR"), "{text}");
    }

    #[test]
    fn viewport_anchor_survives_content_growth_while_scrolled() {
        assert_eq!(adjusted_viewport_top(40, 8, 8, 90), 40);
        assert_eq!(adjusted_viewport_top(40, 8, 11, 90), 37);
        assert_eq!(adjusted_viewport_top(40, 11, 8, 90), 43);
    }

    fn live_resize_rows(
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        renderer: &mut super::super::Renderer,
        adapter: &crate::tui::TuiAdapter,
    ) -> Vec<String> {
        let snapshot = adapter.render_snapshot();
        let area = super::super::conversation_area(terminal.backend().buffer().area);
        let action = super::super::project_action(&snapshot);
        let stack = super::super::main_stack_layout(&snapshot, action.as_ref(), area);
        let transcript = super::super::main_stack_areas(area, &stack)[1];
        terminal
            .draw(|frame| renderer.render(frame, &snapshot))
            .unwrap();
        (transcript.y..transcript.bottom())
            .map(|y| {
                (transcript.x..transcript.right())
                    .map(|x| terminal.backend().buffer().cell((x, y)).unwrap().symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn global_activity_toggle_preserves_answer_reading_position() {
        use codepursuit_protocol::EventSequence;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let directory = tempfile::tempdir().unwrap();
        let config =
            crate::ProductConfig::from_json(include_str!("../../../examples/config.v2.json"))
                .unwrap();
        let descriptor = codepursuit_storage::SessionDescriptor::new(
            config.provider_target().clone(),
            r#"{"schema_version":1}"#,
        )
        .unwrap();
        let mut runtime = crate::SessionRuntime::create(
            directory.path().join("runtime.db"),
            directory.path(),
            config.session_id().clone(),
            config.workspace_id().clone(),
            &descriptor,
            crate::BuiltinToolPolicy::ReadOnly,
            crate::SessionApproval::Deny,
            crate::WorkspaceInstructionPolicy::Disabled,
        )
        .unwrap();

        let mut adapter = crate::tui::tests::adapter(&["Inspect these files"]);
        adapter.terminal_area = Rect::new(0, 0, 120, 24);
        let turn = TurnId::new("turn-0").unwrap();
        let attempt = ModelAttemptId::new("activity-position-attempt").unwrap();
        let answer = format!(
            "```rust\n{}\n```",
            (0..80)
                .map(|index| format!("let step_{index:03} = {index};"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let view = Arc::make_mut(&mut adapter.view);
        view.items.push(transcript_tool(
            1,
            &turn,
            &attempt,
            crate::WORKSPACE_READ_OPERATION,
            "first.rs",
            ToolViewState::Succeeded,
        ));
        view.items.push(transcript_tool(
            2,
            &turn,
            &attempt,
            crate::WORKSPACE_READ_OPERATION,
            "second.rs",
            ToolViewState::Succeeded,
        ));
        view.items.push(assistant_item(3, &turn, &attempt, &answer));
        view.ledger_entries = view.items.len();
        view.cursor = EventSequence(view.items.len() as u64);

        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let groups = &renderer.transcript.activity_layout.as_ref().unwrap().groups;
        assert!(
            groups
                .iter()
                .any(|(range, folded, _, _)| { *range == (1..3) && folded.is_some() })
        );
        adapter.page_scroll(true);
        let before = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(matches!(
            renderer.transcript.reading_anchor,
            Some(ReadingAnchor::Block { block_id: 3, .. })
        ));
        assert!(adapter.selection.is_none());
        assert!(adapter.expandable_focus.is_none());
        assert!(adapter.inspector.is_none());
        let first_numbered = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>| {
            let buffer = terminal.backend().buffer();
            (buffer.area.top()..buffer.area.bottom())
                .find_map(|row| {
                    let text: String = (buffer.area.left()..buffer.area.right())
                        .map(|x| buffer.cell((x, row)).unwrap().symbol())
                        .collect();
                    text.split_whitespace()
                        .find(|word| word.starts_with("step_"))
                        .map(|word| (row, word.to_owned()))
                })
                .expect("PageUp must land in the numbered answer")
        };
        let reading = first_numbered(&terminal);
        let first_index: usize = reading.1.strip_prefix("step_").unwrap().parse().unwrap();
        assert!((1..63).contains(&first_index));
        assert!(!before.join("\n").contains("step_079"));
        let scroll_back = adapter.scroll_back;
        assert!(scroll_back > 0);
        assert!(!before.join("\n").contains("Read files"));
        println!("120x24 before Ctrl+T: {reading:?}");

        for append_turn in [false, true] {
            if append_turn {
                let turn = TurnId::new("activity-position-next-turn").unwrap();
                let attempt = ModelAttemptId::new("activity-position-next-attempt").unwrap();
                let view = Arc::make_mut(&mut adapter.view);
                view.items.push(ProductViewItem {
                    ledger_index: 4,
                    updated_at: 4,
                    content: ProductViewContent::User {
                        turn_id: turn.clone(),
                        text: "Inspect another file".to_owned(),
                        attachments: Vec::new(),
                    },
                });
                view.items.push(transcript_tool(
                    5,
                    &turn,
                    &attempt,
                    crate::WORKSPACE_READ_OPERATION,
                    "later.rs",
                    ToolViewState::Succeeded,
                ));
                view.items
                    .push(assistant_item(6, &turn, &attempt, "The next answer."));
                view.ledger_entries = view.items.len();
                view.cursor = EventSequence(view.items.len() as u64);
            }
            for expanded in [true, false] {
                adapter
                    .key_action(
                        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                        &mut runtime,
                    )
                    .unwrap();
                assert_eq!(adapter.expanded_activity, expanded);
                assert_eq!(adapter.scroll_back, scroll_back);
                assert!(adapter.selection.is_none());
                assert!(adapter.expandable_focus.is_none());
                assert!(adapter.inspector.is_none());
                let after = live_resize_rows(&mut terminal, &mut renderer, &adapter);
                assert!(!after.join("\n").contains("first.rs"));
                assert!(!after.join("\n").contains("second.rs"));
                let after_reading = first_numbered(&terminal);
                println!(
                    "120x24 appended={append_turn}, Ctrl+T expanded={expanded}: {after_reading:?}"
                );
                assert_eq!(
                    after_reading,
                    reading,
                    "Ctrl+T expanded={expanded} after append={append_turn} must keep the first numbered answer line in place; before:\n{}\nafter:\n{}",
                    before.join("\n"),
                    after.join("\n")
                );
            }
        }
    }

    fn live_resize_signal(adapter: &mut crate::tui::TuiAdapter, text: &str) {
        let signal = ProviderLiveSignal::new(
            ModelAttemptId::new("live-resize-attempt").unwrap(),
            text.to_owned(),
            String::new(),
            Vec::new(),
        );
        crate::owner::OwnerAdapter::live_signal(
            adapter,
            signal,
            crate::owner::LiveSignalStats::default(),
        )
        .unwrap();
    }

    fn live_resize_fixture() -> (crate::tui::TuiAdapter, String) {
        let mut adapter = crate::tui::tests::adapter(&["Show the implementation"]);
        adapter.terminal_area = Rect::new(0, 0, 120, 24);
        Arc::make_mut(&mut adapter.view).runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("live-resize-turn").unwrap(),
            state: crate::SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        let text = format!(
            "```rust\n{}\n",
            (0..80)
                .map(|index| format!("let step_{index:03} = \"{}\";", "0123456789".repeat(9)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        live_resize_signal(&mut adapter, &text);
        (adapter, text)
    }

    fn live_resize_anchor(rows: &[String]) -> String {
        rows[0]
            .split_whitespace()
            .find(|word| word.starts_with("step_"))
            .expect("PageUp must land at the start of a numbered code line")
            .to_owned()
    }

    fn check_live_resize_preserves_reading_position(append: bool) {
        let (mut adapter, mut text) = live_resize_fixture();
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        assert_eq!(adapter.scroll_back, 16);
        let wide = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let reading = live_resize_anchor(&wide);

        if append {
            text.push_str("let appended_080 = 80;\n");
            live_resize_signal(&mut adapter, &text);
            let grown = live_resize_rows(&mut terminal, &mut renderer, &adapter);
            assert!(grown[0].contains(&reading), "{}", grown.join("\n"));
            text.push_str("let appended_081 = 81;\n");
            live_resize_signal(&mut adapter, &text);
        }
        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let narrow = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        println!(
            "live anchor {reading}, append={append}: 120-column top={:?}; 80-column top={:?}",
            wide[0], narrow[0]
        );
        assert!(
            narrow[0].contains(&reading),
            "resize must keep the observed code line {reading}, got {:?}",
            narrow[0]
        );
    }

    #[test]
    fn live_resize_preserves_active_code_reading_position() {
        check_live_resize_preserves_reading_position(false);
    }

    #[test]
    fn live_resize_preserves_code_after_same_attempt_append() {
        check_live_resize_preserves_reading_position(true);
    }

    #[test]
    fn live_resize_preserves_prose_after_same_attempt_append() {
        let (mut adapter, _) = live_resize_fixture();
        let mut text = (0..500)
            .map(|index| format!("word_{index:03} &amp;"))
            .collect::<Vec<_>>()
            .join(" ");
        live_resize_signal(&mut adapter, &text);
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        let wide = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let reading = wide[0]
            .split_whitespace()
            .find(|word| word.starts_with("word_"))
            .expect("PageUp must land on a numbered word")
            .to_owned();
        text.push_str(" appended tail");
        live_resize_signal(&mut adapter, &text);
        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let narrow = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(
            narrow[0].contains(&reading),
            "resize must keep the observed word {reading}, got {:?}",
            narrow[0]
        );
    }

    #[test]
    fn live_resize_preserves_inline_code_after_closing_delimiter() {
        let (mut adapter, _) = live_resize_fixture();
        let mut text = format!(
            "`{}",
            (0..500)
                .map(|index| format!("word_{index:03}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        live_resize_signal(&mut adapter, &text);
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        let wide = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let reading = wide[0]
            .split_whitespace()
            .find(|word| word.starts_with("word_"))
            .expect("PageUp must land on a numbered word")
            .to_owned();

        text.push('`');
        live_resize_signal(&mut adapter, &text);
        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let narrow = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        println!(
            "inline anchor {reading}: 120-column top={:?}; 80-column top={:?}",
            wide[0], narrow[0]
        );
        assert!(
            narrow[0].contains(&reading),
            "closing inline code and resizing must keep {reading}, got {:?}",
            narrow[0]
        );
    }

    #[test]
    fn live_resize_preserves_inline_code_after_emphasis_and_unicode() {
        let (mut adapter, _) = live_resize_fixture();
        let mut text = format!(
            "`前文 *emphasis* {}",
            (0..500)
                .map(|index| format!("word_{index:03}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        live_resize_signal(&mut adapter, &text);
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        let wide = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let reading = wide[0]
            .split_whitespace()
            .find(|word| word.starts_with("word_"))
            .expect("PageUp must land on a numbered word")
            .to_owned();
        text.push('`');
        live_resize_signal(&mut adapter, &text);
        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let narrow = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(
            narrow[0].contains(&reading),
            "closing inline code after emphasis must keep {reading}, got {:?}",
            narrow[0]
        );
    }

    #[test]
    fn live_resize_preserves_inline_code_with_normalized_whitespace() {
        let (mut adapter, _) = live_resize_fixture();
        let mut text = format!(
            "` 前文 *emphasis*\n{} ",
            (0..500)
                .map(|index| format!("word_{index:03}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        live_resize_signal(&mut adapter, &text);
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        let wide = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let reading = wide[0]
            .split_whitespace()
            .find(|word| word.starts_with("word_"))
            .expect("PageUp must land on a numbered word")
            .to_owned();
        text.push('`');
        live_resize_signal(&mut adapter, &text);
        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let narrow = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(
            narrow[0].contains(&reading),
            "closing normalized inline code must keep {reading}, got {:?}",
            narrow[0]
        );
    }

    #[test]
    fn live_resize_preserves_code_after_same_attempt_completion() {
        use codepursuit_protocol::EventSequence;

        let (mut adapter, mut text) = live_resize_fixture();
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        let wide = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        let reading = live_resize_anchor(&wide);

        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let narrow = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(narrow[0].contains(&reading), "{}", narrow.join("\n"));

        text.push_str("let appended_080 = 80;\n```\n");
        live_resize_signal(&mut adapter, &text);
        let grown = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(grown[0].contains(&reading), "{}", grown.join("\n"));
        let view = Arc::make_mut(&mut adapter.view);
        view.items.push(assistant_item(
            1,
            &TurnId::new("live-resize-turn").unwrap(),
            &ModelAttemptId::new("live-resize-attempt").unwrap(),
            &text,
        ));
        view.ledger_entries = view.items.len();
        view.cursor = EventSequence(2);
        view.runtime.turn.as_mut().unwrap().state = crate::SnapshotTurnState::Committed;
        adapter.live = None;
        let committed = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(
            committed[0].contains(&reading),
            "completion must keep the observed code line {reading}, got {:?}",
            committed[0]
        );
        terminal.backend_mut().resize(160, 24);
        adapter.terminal_area = Rect::new(0, 0, 160, 24);
        let widened = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        println!(
            "completed anchor {reading}: 80-column top={:?}; 160-column top={:?}",
            committed[0], widened[0]
        );
        assert!(
            widened[0].contains(&reading),
            "resize after completion must keep {reading}, got {:?}",
            widened[0]
        );
        adapter.scroll_back = 0;
        let bottom = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(bottom.join("\n").contains("appended_080"));
        assert!(renderer.transcript.reading_anchor.is_none());
    }

    #[test]
    fn live_resize_does_not_carry_anchor_across_attempt_or_session() {
        use codepursuit_protocol::SessionId;

        let (mut adapter, text) = live_resize_fixture();
        let mut renderer = super::super::Renderer::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        adapter.page_scroll(true);
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(matches!(
            renderer.transcript.reading_anchor,
            Some(ReadingAnchor::Live { .. })
        ));
        let old_top = renderer.transcript.viewport_top;

        let next_attempt = ModelAttemptId::new("live-resize-next-attempt").unwrap();
        crate::owner::OwnerAdapter::live_signal(
            &mut adapter,
            ProviderLiveSignal::new(
                next_attempt.clone(),
                text.clone(),
                String::new(),
                Vec::new(),
            ),
            crate::owner::LiveSignalStats::default(),
        )
        .unwrap();
        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert_eq!(renderer.transcript.viewport_top, old_top);
        assert!(matches!(
            &renderer.transcript.reading_anchor,
            Some(ReadingAnchor::Live { attempt_id, .. }) if attempt_id == &next_attempt
        ));

        adapter.scroll_back = 0;
        let bottom = live_resize_rows(&mut terminal, &mut renderer, &adapter);
        assert!(bottom.join("\n").contains("step_079"));
        assert!(renderer.transcript.reading_anchor.is_none());
        adapter.page_scroll(true);
        live_resize_rows(&mut terminal, &mut renderer, &adapter);

        let (mut next_session, mut next_text) = live_resize_fixture();
        Arc::make_mut(&mut next_session.view).session_id =
            SessionId::new("live-resize-next-session").unwrap();
        next_text.push_str(&"let extra = 1;\n".repeat(30));
        live_resize_signal(&mut next_session, &next_text);
        next_session.terminal_area = Rect::new(0, 0, 80, 24);
        next_session.page_scroll(true);
        let switched = live_resize_rows(&mut terminal, &mut renderer, &next_session);
        let mut fresh = super::super::Renderer::default();
        let expected = live_resize_rows(&mut terminal, &mut fresh, &next_session);
        assert_eq!(switched, expected);
        assert_eq!(
            renderer.transcript.viewport_top,
            fresh.transcript.viewport_top
        );

        Arc::make_mut(&mut next_session.view).last_context = Some(crate::ContextWindowView {
            attempt_id: ModelAttemptId::new("live-resize-attempt").unwrap(),
            kind: crate::ContextDispatchKindView::Compaction,
            active: true,
            compiled_bytes: 200_000,
            image_bytes: 0,
            budget_bytes: 262_144,
            budget_assessment: None,
            usage: Vec::new(),
        });
        let compacted = live_resize_rows(&mut terminal, &mut renderer, &next_session);
        assert!(!compacted.join("\n").contains("step_"));
        assert!(!matches!(
            renderer.transcript.reading_anchor,
            Some(ReadingAnchor::Live { .. })
        ));
    }

    fn check_resize_keeps_reading_position(
        previous_answer: &str,
        answer: &str,
        marker: &str,
        blank_first_line: bool,
    ) {
        use codepursuit_protocol::{EventSequence, SessionId};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        fn append_turn(adapter: &mut crate::tui::TuiAdapter, answer: &str) {
            let view = Arc::make_mut(&mut adapter.view);
            let index = view.items.len() as u64;
            let turn = TurnId::new(format!("append-turn-{index}")).unwrap();
            let attempt = ModelAttemptId::new(format!("append-attempt-{index}")).unwrap();
            view.items.push(ProductViewItem {
                ledger_index: index,
                updated_at: index,
                content: ProductViewContent::User {
                    turn_id: turn.clone(),
                    text: "Continue the review".to_owned(),
                    attachments: Vec::new(),
                },
            });
            view.items
                .push(assistant_item(index + 1, &turn, &attempt, answer));
            view.ledger_entries = view.items.len();
            view.cursor = EventSequence(view.items.len() as u64);
        }

        fn rows(
            terminal: &mut Terminal<TestBackend>,
            renderer: &mut super::super::Renderer,
            snapshot: &RenderSnapshot,
        ) -> Vec<String> {
            let terminal_area = terminal.backend().buffer().area;
            let area = super::super::conversation_area(terminal_area);
            let action = super::super::project_action(snapshot);
            let stack = super::super::main_stack_layout(snapshot, action.as_ref(), area);
            let transcript = super::super::main_stack_areas(area, &stack)[1];
            terminal
                .draw(|frame| renderer.render(frame, snapshot))
                .unwrap();
            (transcript.y..transcript.bottom())
                .map(|y| {
                    (transcript.x..transcript.right())
                        .map(|x| terminal.backend().buffer().cell((x, y)).unwrap().symbol())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        }

        let mut adapter = crate::tui::tests::adapter(&[]);
        adapter.terminal_area = Rect::new(0, 0, 120, 24);
        let view = Arc::make_mut(&mut adapter.view);
        for (turn_index, (question, answer)) in [
            ("Explain the earlier analysis", previous_answer),
            ("Show the implementation", answer),
            ("What remains?", "The implementation is ready for review."),
        ]
        .into_iter()
        .enumerate()
        {
            let turn = TurnId::new(format!("resize-turn-{turn_index}")).unwrap();
            let attempt = ModelAttemptId::new(format!("resize-attempt-{turn_index}")).unwrap();
            let index = (turn_index * 2) as u64;
            view.items.push(ProductViewItem {
                ledger_index: index,
                updated_at: index,
                content: ProductViewContent::User {
                    turn_id: turn.clone(),
                    text: question.to_owned(),
                    attachments: Vec::new(),
                },
            });
            view.items
                .push(assistant_item(index + 1, &turn, &attempt, answer));
        }
        view.ledger_entries = view.items.len();
        view.cursor = EventSequence(view.items.len() as u64);

        let mut renderer = super::super::Renderer::default();
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let initial = adapter.render_snapshot();
        rows(&mut terminal, &mut renderer, &initial);
        adapter.page_scroll(true);
        let scrolled = adapter.render_snapshot();
        assert_eq!(scrolled.scroll_back, 16);
        let wide = rows(&mut terminal, &mut renderer, &scrolled);
        if blank_first_line {
            assert_eq!(
                wide[0].trim(),
                "│",
                "PageUp must land on the empty code line"
            );
        }
        let reading = wide[usize::from(blank_first_line)]
            .split_whitespace()
            .find(|word| word.starts_with(marker))
            .expect("PageUp must land on numbered answer content");
        if blank_first_line {
            assert_eq!(reading, "step_027");
        }
        assert!(renderer.transcript.viewport_top > 0);

        terminal.backend_mut().resize(80, 24);
        adapter.terminal_area = Rect::new(0, 0, 80, 24);
        let resized = adapter.render_snapshot();
        let narrow = rows(&mut terminal, &mut renderer, &resized);
        println!(
            "120-column transcript, anchor {reading}:\n{}\n80-column transcript:\n{}",
            wide.join("\n"),
            narrow.join("\n")
        );
        if blank_first_line {
            assert_eq!(
                narrow[0].trim(),
                "│",
                "resize must keep the empty code line first; the next line was {reading:?}, first row after resize is {:?}",
                narrow[0]
            );
            assert!(
                narrow[1].contains(reading),
                "next line after the empty code line: {:?}",
                narrow[1]
            );
        } else {
            assert!(
                narrow[0].contains(reading),
                "resize must keep the numbered line at the top; read {reading:?} before resize, first row after resize is {:?}",
                narrow[0]
            );
        }

        append_turn(&mut adapter, "A new answer arrived while reading.");
        let grown = adapter.render_snapshot();
        assert_eq!(rows(&mut terminal, &mut renderer, &grown), narrow);

        adapter.page_scroll(false);
        assert_eq!(adapter.scroll_back, 0);
        let at_bottom = adapter.render_snapshot();
        assert!(
            rows(&mut terminal, &mut renderer, &at_bottom)
                .join("\n")
                .contains("A new answer arrived while reading.")
        );
        append_turn(&mut adapter, "LATEST BOTTOM ANSWER");
        let followed = adapter.render_snapshot();
        assert!(
            rows(&mut terminal, &mut renderer, &followed)
                .join("\n")
                .contains("LATEST BOTTOM ANSWER")
        );

        adapter.page_scroll(true);
        let before_switch = adapter.render_snapshot();
        rows(&mut terminal, &mut renderer, &before_switch);
        assert!(renderer.transcript.reading_anchor.is_some());
        let mut next_session = crate::tui::tests::adapter(&[]);
        next_session.terminal_area = Rect::new(0, 0, 80, 24);
        Arc::make_mut(&mut next_session.view).session_id =
            SessionId::new("resize-next-session").unwrap();
        append_turn(&mut next_session, "NEW SESSION ANSWER");
        let switched = next_session.render_snapshot();
        assert!(
            rows(&mut terminal, &mut renderer, &switched)
                .join("\n")
                .contains("NEW SESSION ANSWER")
        );
        assert!(renderer.transcript.reading_anchor.is_none());
    }

    #[test]
    fn resize_preserves_reading_position_when_earlier_answer_reflows() {
        let previous_answer = (0..35)
            .map(|index| {
                format!(
                    "Context {index:03}: the earlier analysis explains the rendering behavior and why the layout width changes."
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let code = format!(
            "```rust\n{}\n```",
            (0..55)
                .map(|index| format!("let step_{index:03} = {index};"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        check_resize_keeps_reading_position(&previous_answer, &code, "step_", false);
    }

    #[test]
    fn resize_preserves_reading_position_when_current_code_lines_reflow() {
        let code = format!(
            "```rust\n{}\n```",
            (0..55)
                .map(|index| format!("let step_{index:03} = \"{}\";", "0123456789".repeat(9)))
                .collect::<Vec<_>>()
                .join("\n")
        );
        check_resize_keeps_reading_position(
            "The earlier analysis is complete.",
            &code,
            "step_",
            false,
        );
    }

    #[test]
    fn resize_preserves_reading_position_inside_long_inline_code() {
        let body = (0..500)
            .map(|index| format!("word_{index:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        let answer = format!("The following values were inspected:\n\n`{body}`");
        check_resize_keeps_reading_position(
            "The earlier analysis is complete.",
            &answer,
            "word_",
            false,
        );
    }

    #[test]
    fn resize_preserves_empty_code_line_before_numbered_content() {
        let code = format!(
            "```rust\n{}\n```",
            (0..55)
                .map(|index| {
                    if index == 26 {
                        String::new()
                    } else {
                        format!("let step_{index:03} = \"{}\";", "0123456789".repeat(9))
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
        check_resize_keeps_reading_position(
            "The earlier analysis is complete.",
            &code,
            "step_",
            true,
        );
    }

    #[test]
    fn live_layout_reuses_highlights_only_for_unchanged_code() {
        use codepursuit_protocol::{EventSequence, SessionId};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;

        fn draw(
            renderer: &mut super::super::Renderer,
            snapshot: &RenderSnapshot,
            width: u16,
        ) -> Buffer {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| renderer.render(frame, snapshot))
                .unwrap()
                .buffer
                .clone()
        }

        fn check(
            label: &str,
            renderer: &mut super::super::Renderer,
            snapshot: &RenderSnapshot,
            width: u16,
            expected_highlights: usize,
        ) -> (Buffer, usize) {
            let previous_top = renderer.transcript.viewport_top;
            let previous_scroll = renderer.transcript.last_scroll_back;
            let (actual, highlights, wraps) =
                markdown::measured(|| draw(renderer, snapshot, width));
            let mut fresh = super::super::Renderer::default();
            fresh.transcript.sync(&snapshot.view);
            fresh.transcript.viewport_top = previous_top;
            fresh.transcript.last_scroll_back = previous_scroll;
            let (expected, fresh_highlights, _) =
                markdown::measured(|| draw(&mut fresh, snapshot, width));
            println!(
                "{label}: highlighter={highlights}, fresh_highlighter={fresh_highlights}, wrap={wraps}"
            );
            assert_eq!(actual, expected);
            assert_eq!(
                renderer.transcript.visible_links(),
                fresh.transcript.visible_links()
            );
            assert_eq!(
                renderer.transcript.viewport_top,
                fresh.transcript.viewport_top
            );
            assert_eq!(highlights, expected_highlights, "actual highlighter calls");
            (actual, wraps)
        }

        fn replace_text(snapshot: &mut RenderSnapshot, text: String) {
            let mut live = snapshot.live.as_ref().unwrap().as_ref().clone();
            live.assistant_text = text;
            snapshot.live = Some(Arc::new(live));
        }

        let turn = TurnId::new("highlight-cache-turn").unwrap();
        let attempt = ModelAttemptId::new("highlight-cache-attempt").unwrap();
        let mut snapshot = snapshot(&[]);
        let view = Arc::make_mut(&mut snapshot.view);
        let history = format!(
            "{}[history](src/history.rs#L2)",
            "history paragraph\n\n".repeat(30)
        );
        view.items
            .push(assistant_item(0, &turn, &attempt, &history));
        view.cursor = EventSequence(1);
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn,
            state: crate::SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        let base = "[late][target]\n\n```rust\nlet value = 1;\n```\n";
        snapshot.live = Some(Arc::new(ProviderLiveSignal::new(
            attempt,
            base.to_owned(),
            String::new(),
            Vec::new(),
        )));

        let mut renderer = super::super::Renderer::default();
        check("initial", &mut renderer, &snapshot, 80, 1);
        assert!(
            renderer
                .transcript
                .visible_links()
                .iter()
                .any(|link| link.target.as_ref() == "src/history.rs#L2")
        );
        replace_text(&mut snapshot, format!("{base}\nappended text\n"));
        check("append", &mut renderer, &snapshot, 80, 0);

        let mut same_body = snapshot.live.as_ref().unwrap().as_ref().clone();
        same_body.response_bytes += 1;
        snapshot.live = Some(Arc::new(same_body));
        check("same body status", &mut renderer, &snapshot, 80, 0);

        snapshot.scroll_back = 4;
        check("scroll", &mut renderer, &snapshot, 80, 0);
        let anchor = renderer.transcript.viewport_top;
        assert!(anchor > 0);
        replace_text(
            &mut snapshot,
            format!("{base}\nappended text\n\nextra paragraph\n"),
        );
        check("append while scrolled", &mut renderer, &snapshot, 80, 0);
        assert_eq!(renderer.transcript.viewport_top, anchor);
        snapshot.scroll_back = 0;
        check("return to bottom", &mut renderer, &snapshot, 80, 0);

        let changed = format!(
            "{}\nappended text\n",
            base.replace("value = 1", "value = 2")
        );
        replace_text(&mut snapshot, changed.clone());
        check("code changed", &mut renderer, &snapshot, 80, 1);
        let python = changed.replacen("```rust", "```python", 1);
        replace_text(&mut snapshot, python.clone());
        check("language changed", &mut renderer, &snapshot, 80, 1);
        let (_, wraps) = check("width changed", &mut renderer, &snapshot, 36, 0);
        assert!(wraps > 0);

        let resolved = format!("{python}\n[target]: src/late.rs#L7\n");
        replace_text(&mut snapshot, resolved);
        let (buffer, _) = check("late reference", &mut renderer, &snapshot, 36, 0);
        let displayed: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(displayed.contains("src/late.rs#L7"), "{displayed}");

        let quoted =
            "[late][target]\n\n> ```python\n> let value = 2;\n> ```\n\n[target]: src/late.rs#L7\n";
        replace_text(&mut snapshot, quoted.to_owned());
        let (quoted_buffer, _) = check("quote structure", &mut renderer, &snapshot, 36, 0);
        assert_ne!(quoted_buffer, buffer);
        let two_blocks = format!("{quoted}\n```rust\nlet second = 3;\n```\n");
        replace_text(&mut snapshot, two_blocks.clone());
        check("add second block", &mut renderer, &snapshot, 36, 1);
        let second_changed = two_blocks.replace("second = 3", "second = 4");
        replace_text(&mut snapshot, second_changed.clone());
        check("change second block", &mut renderer, &snapshot, 36, 1);
        replace_text(&mut snapshot, quoted.to_owned());
        check("remove second block", &mut renderer, &snapshot, 36, 0);
        replace_text(&mut snapshot, second_changed.clone());
        check("restore removed block", &mut renderer, &snapshot, 36, 1);
        replace_text(
            &mut snapshot,
            second_changed.replacen("```python", "```b20-unknown-language", 1),
        );
        check("unknown language", &mut renderer, &snapshot, 36, 1);
        replace_text(&mut snapshot, second_changed);
        check("restore language", &mut renderer, &snapshot, 36, 1);
        replace_text(&mut snapshot, quoted.to_owned());
        check("single block", &mut renderer, &snapshot, 36, 0);

        let mut next_attempt = snapshot.live.as_ref().unwrap().as_ref().clone();
        next_attempt.attempt_id = ModelAttemptId::new("highlight-cache-next-attempt").unwrap();
        snapshot.live = Some(Arc::new(next_attempt));
        check("new attempt", &mut renderer, &snapshot, 36, 1);
        let live = snapshot.live.take().unwrap();
        check("clear live", &mut renderer, &snapshot, 36, 0);
        assert!(renderer.transcript.live_layout.is_none());
        snapshot.live = Some(live);
        check("after clear", &mut renderer, &snapshot, 36, 1);
        Arc::make_mut(&mut snapshot.view).session_id =
            SessionId::new("highlight-cache-next-session").unwrap();
        check("new session", &mut renderer, &snapshot, 36, 1);
    }

    #[test]
    fn live_layout_reuses_signal_and_matches_fresh_render_after_changes() {
        use codepursuit_core::{
            ObservedAssistantItemMetadata, ProviderOutputObservationMetadata, SemanticLedgerEntry,
            SessionState,
        };
        use codepursuit_protocol::{
            AssistantItemId, EventSequence, ProviderLiveToolCall, SessionId, ToolCallId,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;

        fn render(
            renderer: &mut super::super::Renderer,
            snapshot: &RenderSnapshot,
            width: u16,
        ) -> Buffer {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| renderer.render(frame, snapshot))
                .unwrap()
                .buffer
                .clone()
        }

        fn matches_fresh(
            renderer: &mut super::super::Renderer,
            snapshot: &RenderSnapshot,
            width: u16,
        ) -> Buffer {
            matches_fresh_counted(renderer, snapshot, width).0
        }

        fn matches_fresh_counted(
            renderer: &mut super::super::Renderer,
            snapshot: &RenderSnapshot,
            width: u16,
        ) -> (Buffer, usize) {
            let before = MARKDOWN_LINES_COUNT.get();
            let actual = render(renderer, snapshot, width);
            let markdown_calls = MARKDOWN_LINES_COUNT.get() - before;
            let mut fresh = super::super::Renderer::default();
            let expected = render(&mut fresh, snapshot, width);
            assert_eq!(actual, expected);
            assert_eq!(
                renderer.transcript.visible_links(),
                fresh.transcript.visible_links()
            );
            (actual, markdown_calls)
        }

        fn text(buffer: &Buffer) -> String {
            buffer.content().iter().map(|cell| cell.symbol()).collect()
        }

        let turn = TurnId::new("live-cache-turn").unwrap();
        let attempt = ModelAttemptId::new("live-cache-attempt").unwrap();
        let history = format!(
            "```rust\n{}\n```\n\n[history-link](src/tui.rs#L2)",
            "let history = 1;\n".repeat(24)
        );
        let mut snapshot = snapshot(&[]);
        let view = Arc::make_mut(&mut snapshot.view);
        view.items
            .push(assistant_item(0, &turn, &attempt, &history));
        view.cursor = EventSequence(1);
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn.clone(),
            state: crate::SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        snapshot.live = Some(Arc::new(ProviderLiveSignal::new(
            attempt.clone(),
            "第一段中文 live\n\n```rust\nlet value = 1;\n```".to_owned(),
            String::new(),
            Vec::new(),
        )));

        let mut renderer = super::super::Renderer::default();
        let initial = matches_fresh(&mut renderer, &snapshot, 80);
        assert!(text(&initial).contains("let value = 1"));
        assert!(
            renderer
                .transcript
                .visible_links()
                .iter()
                .any(|link| link.target.as_ref() == "src/tui.rs#L2")
        );
        let layout_lines = |renderer: &super::super::Renderer| {
            renderer
                .transcript
                .live_layout
                .as_ref()
                .unwrap()
                .layout
                .as_ref()
                .unwrap()
                .lines
                .as_ptr()
        };
        let lines = layout_lines(&renderer);
        matches_fresh(&mut renderer, &snapshot, 80);
        assert_eq!(layout_lines(&renderer), lines);
        snapshot.scroll_back = 4;
        matches_fresh(&mut renderer, &snapshot, 80);
        assert_eq!(layout_lines(&renderer), lines);
        let anchor = renderer.transcript.viewport_top;

        let mut same_body = snapshot.live.as_ref().unwrap().as_ref().clone();
        same_body.response_bytes += 1;
        snapshot.live = Some(Arc::new(same_body));
        let (_, same_body_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert_eq!(renderer.transcript.viewport_top, anchor);

        snapshot.scroll_back = 0;
        let mut with_tool = snapshot.live.as_ref().unwrap().as_ref().clone();
        with_tool.tool_calls.push(ProviderLiveToolCall {
            tool_call_id: ToolCallId::new("live-cache-tool").unwrap(),
            name: "workspace.read".to_owned(),
            arguments: "{}".to_owned(),
        });
        snapshot.live = Some(Arc::new(with_tool));
        let (updated, tool_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert!(text(&updated).contains("proposed"));

        snapshot.live = Some(Arc::new(ProviderLiveSignal::new(
            attempt.clone(),
            "REPLACED 中文 live\n\n```rust\nlet value = 2;\n```".to_owned(),
            String::new(),
            snapshot.live.as_ref().unwrap().tool_calls.clone(),
        )));
        let (replaced, changed_body_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert!(text(&replaced).contains("REPLACED"));
        assert_eq!(changed_body_calls, 1);
        assert!(Arc::ptr_eq(
            &renderer.transcript.live_layout.as_ref().unwrap().signal,
            snapshot.live.as_ref().unwrap()
        ));
        let (_, changed_width_calls) = matches_fresh_counted(&mut renderer, &snapshot, 36);
        assert_eq!(changed_width_calls, 1);
        assert_eq!(renderer.transcript.live_layout.as_ref().unwrap().width, 36);

        Arc::make_mut(&mut snapshot.view)
            .runtime
            .turn
            .as_mut()
            .unwrap()
            .state = crate::SnapshotTurnState::Interrupted;
        let stopped = matches_fresh(&mut renderer, &snapshot, 80);
        assert!(text(&stopped).contains("unfinished response is not saved"));
        Arc::make_mut(&mut snapshot.view).current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: attempt.clone(),
            outcome: Some(crate::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: Some(
                codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 262_699,
                    limit_bytes: 262_144,
                },
            ),
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        let rejected = matches_fresh(&mut renderer, &snapshot, 80);
        assert!(text(&rejected).contains("response was not accepted locally"));

        let ledger = vec![
            SemanticLedgerEntry::FinalAssistantItemCommitted {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                assistant_item_id: AssistantItemId::new("assistant-0").unwrap(),
                text: history,
                continuation: None,
            },
            SemanticLedgerEntry::ProviderOutputObserved {
                turn_id: turn.clone(),
                attempt_id: attempt.clone(),
                observation: ProviderOutputObservationMetadata::new(
                    vec![
                        ObservedAssistantItemMetadata::new(
                            AssistantItemId::new("observed").unwrap(),
                            4,
                            4,
                        )
                        .unwrap(),
                    ],
                    0,
                    0,
                )
                .unwrap(),
            },
        ];
        let state = SessionState::new(snapshot.view.session_id.clone());
        let mut view = ProductView::new(&state, &ledger, EventSequence(2));
        view.runtime.turn = snapshot.view.runtime.turn.clone();
        view.runtime.turn.as_mut().unwrap().state = crate::SnapshotTurnState::Active;
        snapshot.view = Arc::new(view);
        matches_fresh(&mut renderer, &snapshot, 80);
        Arc::make_mut(&mut snapshot.view)
            .runtime
            .turn
            .as_mut()
            .unwrap()
            .state = crate::SnapshotTurnState::Interrupted;
        let (saved, saved_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert!(text(&saved).contains("unfinished output observation saved"));
        assert!(text(&saved).contains("not executed"));

        Arc::make_mut(&mut snapshot.view).last_context = Some(crate::ContextWindowView {
            attempt_id: attempt.clone(),
            kind: crate::ContextDispatchKindView::Compaction,
            active: false,
            compiled_bytes: 128,
            image_bytes: 0,
            budget_bytes: 256,
            budget_assessment: None,
            usage: Vec::new(),
        });
        let (hidden, hidden_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert!(!text(&hidden).contains("REPLACED"));
        assert!(
            renderer
                .transcript
                .live_layout
                .as_ref()
                .unwrap()
                .layout
                .is_none()
        );

        let view = Arc::make_mut(&mut snapshot.view);
        view.last_context = None;
        view.runtime.turn.as_mut().unwrap().state = crate::SnapshotTurnState::Active;
        let (_, restored_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);

        Arc::make_mut(&mut snapshot.view).last_context = Some(crate::ContextWindowView {
            attempt_id: attempt.clone(),
            kind: crate::ContextDispatchKindView::Compaction,
            active: false,
            compiled_bytes: 128,
            image_bytes: 0,
            budget_bytes: 256,
            budget_assessment: None,
            usage: Vec::new(),
        });
        matches_fresh(&mut renderer, &snapshot, 80);
        let mut changed_hidden = snapshot.live.as_ref().unwrap().as_ref().clone();
        changed_hidden.assistant_text = "new text after compaction".to_owned();
        snapshot.live = Some(Arc::new(changed_hidden));
        let (hidden, changed_hidden_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert!(!text(&hidden).contains("REPLACED"));
        assert!(!text(&hidden).contains("new text after compaction"));
        Arc::make_mut(&mut snapshot.view).last_context = None;
        let (restored, reparsed_after_hidden) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert!(text(&restored).contains("new text after compaction"));
        assert_eq!(reparsed_after_hidden, 1);

        let mut next_attempt = snapshot.live.as_ref().unwrap().as_ref().clone();
        next_attempt.attempt_id = ModelAttemptId::new("live-cache-next-attempt").unwrap();
        snapshot.live = Some(Arc::new(next_attempt));
        let (_, changed_attempt_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert_eq!(changed_attempt_calls, 1);
        let signal = snapshot.live.take().unwrap();
        matches_fresh(&mut renderer, &snapshot, 80);
        assert!(renderer.transcript.live_layout.is_none());

        snapshot.live = Some(signal);
        let (_, after_clear_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert_eq!(after_clear_calls, 1);
        Arc::make_mut(&mut snapshot.view).session_id = SessionId::new("live-cache-next").unwrap();
        renderer.transcript.sync(&snapshot.view);
        assert!(renderer.transcript.live_layout.is_none());
        let (_, next_session_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert_eq!(next_session_calls, 1);

        let mut whitespace = snapshot.live.as_ref().unwrap().as_ref().clone();
        whitespace.assistant_text = "\n".to_owned();
        whitespace.tool_calls.clear();
        snapshot.live = Some(Arc::new(whitespace));
        let (_, whitespace_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert_eq!(whitespace_calls, 1);
        assert!(
            renderer
                .transcript
                .live_layout
                .as_ref()
                .unwrap()
                .layout
                .is_none()
        );
        let mut whitespace_signal = snapshot.live.as_ref().unwrap().as_ref().clone();
        whitespace_signal.response_bytes += 1;
        snapshot.live = Some(Arc::new(whitespace_signal));
        let (_, whitespace_reuse_calls) = matches_fresh_counted(&mut renderer, &snapshot, 80);
        assert_eq!(whitespace_reuse_calls, 0);
        assert_eq!(
            [
                same_body_calls,
                tool_calls,
                saved_calls,
                hidden_calls,
                restored_calls,
                changed_hidden_calls
            ],
            [0, 0, 0, 0, 0, 0],
            "unchanged live text should be reused, and hidden text should not be parsed"
        );
    }

    #[test]
    fn live_assistant_text_keeps_its_row_when_it_becomes_durable() {
        let text = "stable response";
        let turn_id = TurnId::new("stable-response-turn").unwrap();
        let attempt_id = ModelAttemptId::new("stable-response-attempt").unwrap();
        let mut live = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut live.view);
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn_id.clone(),
            state: crate::SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        live.provider_activity = Some(crate::tui::ProviderActivity {
            attempt_id: attempt_id.clone(),
            finished_at: None,
            stage: crate::tui::ProviderActivityStage::Responding,
        });
        live.live = Some(std::sync::Arc::new(ProviderLiveSignal::new(
            attempt_id.clone(),
            text.to_owned(),
            String::new(),
            Vec::new(),
        )));

        let mut durable = live.clone();
        durable.live = None;
        durable.provider_activity = None;
        let view = std::sync::Arc::make_mut(&mut durable.view);
        view.items
            .push(assistant_item(0, &turn_id, &attempt_id, text));
        view.cursor = codepursuit_protocol::EventSequence(1);

        let mut cache = TranscriptCache::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(50, 14)).unwrap();
        cache.sync(&live.view);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &live))
            .unwrap();
        let live_row = terminal
            .backend()
            .buffer()
            .content()
            .chunks(50)
            .position(|cells| {
                cells
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains(text)
            })
            .unwrap();

        cache.sync(&durable.view);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &durable))
            .unwrap();
        let durable_row = terminal
            .backend()
            .buffer()
            .content()
            .chunks(50)
            .position(|cells| {
                cells
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains(text)
            })
            .unwrap();

        assert_eq!(
            live_row, durable_row,
            "the same assistant text moved from row {live_row} to {durable_row}"
        );
    }

    #[test]
    fn table_layout_survives_live_to_durable_and_link_hits_follow_resize() {
        let text = concat!(
            "| Topic | Source |\n",
            "| --- | ---: |\n",
            "| 前👩\u{200d}💻 | [src/a.rs](src/a.rs#L2) |\n",
            "| longer name | [src/super_long_name.rs](src/super_long_name.rs#L3) |\n",
        );
        let turn_id = TurnId::new("table-layout-turn").unwrap();
        let attempt_id = ModelAttemptId::new("table-layout-attempt").unwrap();
        let mut live = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut live.view);
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: turn_id.clone(),
            state: crate::SnapshotTurnState::Active,
            pending_approvals: Vec::new(),
            pending_interaction: None,
        });
        live.provider_activity = Some(crate::tui::ProviderActivity {
            attempt_id: attempt_id.clone(),
            finished_at: None,
            stage: crate::tui::ProviderActivityStage::Responding,
        });
        live.live = Some(std::sync::Arc::new(ProviderLiveSignal::new(
            attempt_id.clone(),
            text.to_owned(),
            String::new(),
            Vec::new(),
        )));
        let mut durable = live.clone();
        durable.live = None;
        durable.provider_activity = None;
        let view = std::sync::Arc::make_mut(&mut durable.view);
        view.items
            .push(assistant_item(0, &turn_id, &attempt_id, text));
        view.cursor = codepursuit_protocol::EventSequence(1);

        let mut cache = TranscriptCache::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        cache.sync(&live.view);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &live))
            .unwrap();
        let wide_live = terminal.backend().buffer().clone();
        cache.sync(&durable.view);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &durable))
            .unwrap();
        assert_eq!(terminal.backend().buffer(), &wide_live);

        let assert_links =
            |cache: &TranscriptCache,
             terminal: &ratatui::Terminal<ratatui::backend::TestBackend>| {
                for (target, expected) in [
                    ("src/a.rs#L2", "src/a.rs"),
                    ("src/super_long_name.rs#L3", "src/super_long_name.rs"),
                ] {
                    let hits: Vec<_> = cache
                        .visible_links()
                        .iter()
                        .filter(|link| link.target.as_ref() == target)
                        .collect();
                    assert!(!hits.is_empty(), "missing hit area for {target}");
                    let mut rendered = String::new();
                    for hit in hits {
                        assert_eq!(hit.area.height, 1);
                        for x in hit.area.x..hit.area.x + hit.area.width {
                            rendered.push_str(
                                terminal
                                    .backend()
                                    .buffer()
                                    .cell((x, hit.area.y))
                                    .unwrap()
                                    .symbol(),
                            );
                        }
                    }
                    assert_eq!(rendered, expected);
                }
                let hit = cache
                    .visible_links()
                    .iter()
                    .find(|link| link.target.as_ref() == "src/a.rs#L2")
                    .unwrap();
                let padding_x = hit.area.x - 1;
                assert_eq!(
                    terminal
                        .backend()
                        .buffer()
                        .cell((padding_x, hit.area.y))
                        .unwrap()
                        .symbol(),
                    " "
                );
                assert!(!cache.visible_links().iter().any(|link| {
                    link.area.y == hit.area.y
                        && link.area.x <= padding_x
                        && padding_x < link.area.x + link.area.width
                }));
            };
        assert_links(&cache, &terminal);

        terminal.backend_mut().resize(32, 16);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &durable))
            .unwrap();
        assert_links(&cache, &terminal);
        let narrow_durable = terminal.backend().buffer().clone();

        let mut live_cache = TranscriptCache::default();
        let mut live_terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(32, 16)).unwrap();
        live_cache.sync(&live.view);
        live_terminal
            .draw(|frame| live_cache.render(frame, frame.area(), &live))
            .unwrap();
        assert_eq!(live_terminal.backend().buffer(), &narrow_durable);
    }

    #[test]
    fn table_halfwidth_katakana_keeps_column_and_source_link_hit_aligned() {
        assert_table_source_links_match_drawn_cells("ｶﾞ", "ｶ");
    }

    #[test]
    fn table_halfwidth_katakana_clear_updates_both_terminal_cells() {
        let text = concat!(
            "| N | Source |\n| --- | --- |\n",
            "| ｶﾞ | [a](a) |\n| x | [b](b) |\n| ﾊﾟ | [c](c) |\n",
            "| ｻﾞ\u{301} | [d](d) |\n",
        );
        let turn_id = TurnId::new("table-clear-turn").unwrap();
        let attempt_id = ModelAttemptId::new("table-clear-attempt").unwrap();
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items
            .push(assistant_item(0, &turn_id, &attempt_id, text));
        view.cursor = codepursuit_protocol::EventSequence(1);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let before = terminal.backend().buffer();
        let empty = ratatui::buffer::Buffer::empty(before.area);
        let changes = before.diff(&empty);
        for (base, mark) in [('ｶ', "ﾞ"), ('ﾊ', "ﾟ"), ('ｻ', "ﾞ\u{301}")] {
            let (x, y) = (0..12u16)
                .flat_map(|y| (0..80u16).map(move |x| (x, y)))
                .find(|&position| before.cell(position).unwrap().symbol().starts_with(base))
                .expect("the table must display the halfwidth katakana");
            assert_eq!(
                format!(
                    "{}{}",
                    before.cell((x, y)).unwrap().symbol(),
                    before.cell((x + 1, y)).unwrap().symbol()
                ),
                format!("{base}{mark}")
            );
            for expected_x in [x, x + 1] {
                assert!(
                    changes.iter().any(|(column, row, cell)| {
                        *column == expected_x && *row == y && cell.symbol() == " "
                    }),
                    "clearing the table must erase terminal cell ({expected_x}, {y})"
                );
            }
        }
    }

    #[test]
    fn table_tab_keeps_column_and_source_link_hit_aligned() {
        assert_table_source_links_match_drawn_cells("a\tb", "a");
    }

    fn assert_table_source_links_match_drawn_cells(first_cell: &str, marker: &str) {
        let text =
            format!("| N | Source |\n| --- | --- |\n| {first_cell} | [a](a) |\n| x | [b](b) |\n");
        let turn_id = TurnId::new("table-cell-width-turn").unwrap();
        let attempt_id = ModelAttemptId::new("table-cell-width-attempt").unwrap();
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items
            .push(assistant_item(0, &turn_id, &attempt_id, &text));
        view.cursor = codepursuit_protocol::EventSequence(1);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let locate = |marker: &str, label: &str| {
            let (marker_x, y) = (0..12u16)
                .flat_map(|y| (0..80u16).map(move |x| (x, y)))
                .find(|&position| buffer.cell(position).unwrap().symbol().starts_with(marker))
                .unwrap_or_else(|| panic!("missing rendered {marker:?}"));
            let separator = (marker_x + 1..80u16)
                .find(|&x| buffer.cell((x, y)).unwrap().symbol() == "│")
                .expect("table row needs a column separator");
            let label_x = (separator + 1..80u16)
                .find(|&x| buffer.cell((x, y)).unwrap().symbol() == label)
                .unwrap_or_else(|| panic!("missing rendered {label:?} after separator"));
            (marker_x, label_x, y, separator)
        };
        let (first_x, a_x, a_y, a_separator) = locate(marker, "a");
        let (_, b_x, b_y, b_separator) = locate("x", "b");
        for (target, x, y) in [("a", a_x, a_y), ("b", b_x, b_y)] {
            let hit = cache
                .visible_links()
                .iter()
                .find(|link| link.target.as_ref() == target)
                .unwrap();
            assert_eq!(hit.area, Rect::new(x, y, 1, 1), "hit must match {target:?}");
            let padding_x = x - 1;
            assert_eq!(buffer.cell((padding_x, y)).unwrap().symbol(), " ");
            assert!(!cache.visible_links().iter().any(|link| {
                link.area.y == y
                    && link.area.x <= padding_x
                    && padding_x < link.area.x + link.area.width
            }));
        }
        assert_eq!(a_x, b_x, "source labels should share a column");
        assert_eq!(a_separator, b_separator, "column boundaries should align");
        if first_cell == "a\tb" {
            for x in first_x + 1..first_x + 5 {
                assert_eq!(buffer.cell((x, a_y)).unwrap().symbol(), " ");
            }
            assert_eq!(buffer.cell((first_x + 5, a_y)).unwrap().symbol(), "b");
        }
    }

    fn snapshot(inputs: &[&str]) -> RenderSnapshot {
        let adapter = crate::tui::tests::adapter(inputs);
        adapter.draw().unwrap();
        adapter.mailbox.slot.lock().unwrap().latest.take().unwrap()
    }

    #[test]
    fn context_summary_metrics_keep_provider_source_visible_at_narrow_width() {
        let item = ProductViewItem {
            ledger_index: 4,
            updated_at: 4,
            content: ProductViewContent::ContextSummary {
                context_epoch: codepursuit_protocol::ContextEpoch(2),
                covered_ledger_entries: 3,
                text: "kept the pending work".to_owned(),
                usage: vec![ProviderUsageView {
                    source: crate::UsageSourceView::ProviderReported,
                    finality: UsageFinalityView::Final,
                    input_tokens: Some(321),
                    output_tokens: Some(12),
                    cache_creation_input_tokens: Some(2),
                    cached_input_tokens: Some(4),
                    reasoning_tokens: None,
                    total_tokens: Some(333),
                }],
                elapsed_millis: Some(19),
                diagnostics: vec![ProviderDiagnosticView {
                    event_type: "anthropic.input_transformations.model_binding_mismatch".to_owned(),
                    disposition: crate::ProviderDiagnosticDispositionView::Informational,
                }],
            },
        };
        let block = project_block((0, &item));
        let layout = block_layout(&block.content, &snapshot(&[]), 28, false);
        let text = layout
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Provider usage"), "{text}");
        assert!(text.contains("input 321"), "{text}");
        assert!(text.contains("cache creation 2"), "{text}");
        assert!(text.contains("cache read 4"), "{text}");
        assert!(text.contains("Summary elapsed (local)"), "{text}");
        assert!(text.contains("model_binding_mismatch"), "{text}");
        assert!(layout.height > layout.lines.len(), "{text}");
    }

    #[test]
    fn local_shell_history_is_compact_and_expands_to_escaped_bounded_result() {
        let result = codepursuit_protocol::ToolResult::json(
            serde_json::json!({
                "sandbox": "strong",
                "filesystem": "workspace_rw",
                "network": "denied",
                "termination": "exited",
                "exit_code": 0,
                "stdout": "first line\n\u{1b}[31msecond line\u{1b}[0m",
                "stderr": "",
                "stdout_omitted_bytes": 0,
                "stderr_omitted_bytes": 0
            })
            .to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 2,
            content: ProductViewContent::LocalShell(Box::new(crate::view::LocalShellView {
                turn_id: TurnId::new("transcript-shell-turn").unwrap(),
                command: "printf shell-output\nprintf the complete second command line".to_owned(),
                scope: codepursuit_protocol::LocalShellScope::Workspace,
                outcome: Some(codepursuit_protocol::EffectOutcome::Applied),
                result: Some(result),
            })),
        });
        snapshot.process_live = Some(crate::owner::ProcessLiveOutput {
            owner: crate::owner::ProcessOutputOwner::LocalShell(
                TurnId::new("transcript-shell-turn").unwrap(),
            ),
            stdout: "live stdout tail".to_owned(),
            stderr: "live stderr tail".to_owned(),
            stdout_omitted_bytes: 12,
            stderr_omitted_bytes: 0,
        });
        let block = project_block((0, &snapshot.view.items[0]));

        let compact = compact_local_shell_layout(&block.content, &snapshot, 80, false)
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(compact.contains("! printf shell-output"), "{compact}");
        assert!(compact.contains("workspace · completed"), "{compact}");
        assert!(compact.contains("second line"), "{compact}");
        assert!(compact.contains("live stdout tail"), "{compact}");
        assert!(!compact.contains("filesystem:"), "{compact}");

        let expanded = block_layout(&block.content, &snapshot, 80, false)
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("filesystem: workspace_rw"), "{expanded}");
        assert!(
            expanded.contains("command: printf shell-output"),
            "{expanded}"
        );
        assert!(
            expanded.contains("printf the complete second command line"),
            "{expanded}"
        );
        assert!(expanded.contains("first line"), "{expanded}");
        assert!(expanded.contains("second line"), "{expanded}");
        assert!(expanded.contains("live stdout tail"), "{expanded}");
        assert!(expanded.contains("live stderr tail"), "{expanded}");
        assert!(expanded.contains("12 earlier bytes omitted"), "{expanded}");
        assert!(expanded.contains("\\u{001B}[31m"), "{expanded}");
        assert!(
            !expanded.contains('\u{1b}'),
            "raw terminal escape escaped transcript: {expanded:?}"
        );
    }

    #[test]
    fn expanded_local_shell_keeps_capture_gaps_and_omissions_next_to_each_stream() {
        let payload = serde_json::json!({
            "sandbox": "guarded",
            "filesystem": "host",
            "network": "host",
            "termination": "exited",
            "exit_code": 7,
            "stdout": "retained output \u{1b}[31mred\u{1b}[0m\n",
            "stdout_capture_end": "drain_deadline",
            "stdout_omitted_bytes": 17,
            "stderr": "",
            "stderr_capture_end": "drain_deadline",
            "stderr_omitted_bytes": 0,
        });
        let make_result = |sensitivity| {
            codepursuit_protocol::ToolResult::json(
                payload.to_string(),
                sensitivity,
                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
            )
            .unwrap()
        };
        let mut snapshot = snapshot(&[]);
        std::sync::Arc::make_mut(&mut snapshot.view)
            .items
            .push(ProductViewItem {
                ledger_index: 41,
                updated_at: 41,
                content: ProductViewContent::LocalShell(Box::new(crate::view::LocalShellView {
                    turn_id: TurnId::new("transcript-shell-capture-turn").unwrap(),
                    command: "run shell command".to_owned(),
                    scope: codepursuit_protocol::LocalShellScope::Host,
                    outcome: Some(codepursuit_protocol::EffectOutcome::Failed),
                    result: Some(make_result(ToolResultSensitivity::Workspace)),
                })),
            });
        let render = |snapshot: &RenderSnapshot| {
            let mut block = project_block((0, &snapshot.view.items[0]));
            ensure_block_layout(&mut block, snapshot, 120);
            block
                .layout
                .unwrap()
                .lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };

        let compact = render(&snapshot);
        assert!(
            compact.contains("stdout: output incomplete (capture ended: drain_deadline)"),
            "{compact}"
        );
        assert!(
            compact.contains("stdout: 17 bytes unavailable (no retained artifact)"),
            "{compact}"
        );
        snapshot.expanded_ids.insert(41);
        let expanded = render(&snapshot);
        assert!(expanded.contains("host · failed"), "{expanded}");
        assert!(expanded.contains("exit 7"), "{expanded}");
        let stdout = expanded.split_once("    stdout\n").unwrap().1;
        let (stdout, stderr) = stdout.split_once("\n    stderr\n").unwrap();
        assert!(
            stdout.contains("stdout: output incomplete (capture ended: drain_deadline)"),
            "{expanded}"
        );
        assert!(
            stdout.contains("stdout: 17 bytes unavailable (no retained artifact)"),
            "{expanded}"
        );
        assert!(
            stdout.contains("retained output \\u{001B}[31mred"),
            "{expanded}"
        );
        assert_eq!(expanded.matches("retained output").count(), 1, "{expanded}");
        assert!(
            stderr.contains("stderr: output incomplete (capture ended: drain_deadline)"),
            "{expanded}"
        );
        assert!(!stderr.contains("bytes unavailable"), "{expanded}");
        assert!(!expanded.contains('\u{1b}'), "{expanded:?}");

        let ProductViewContent::LocalShell(shell) =
            &mut std::sync::Arc::make_mut(&mut snapshot.view).items[0].content
        else {
            unreachable!()
        };
        shell.result = Some(make_result(ToolResultSensitivity::Sensitive));
        let sensitive = render(&snapshot);
        assert!(
            sensitive.contains("Sensitive output withheld"),
            "{sensitive}"
        );
        assert!(!sensitive.contains("retained output"), "{sensitive}");
        assert!(!sensitive.contains("drain_deadline"), "{sensitive}");
        assert!(!sensitive.contains("bytes unavailable"), "{sensitive}");
    }

    #[test]
    fn context_rows_are_compact_until_their_own_entry_is_expanded() {
        let item = ProductViewItem {
            ledger_index: 44,
            updated_at: 44,
            content: ProductViewContent::ContextSummary {
                context_epoch: codepursuit_protocol::ContextEpoch(3),
                covered_ledger_entries: 7,
                text: "## Summary\nkeep the pending work".to_owned(),
                usage: vec![ProviderUsageView {
                    source: crate::UsageSourceView::ProviderReported,
                    finality: UsageFinalityView::Final,
                    input_tokens: Some(321),
                    output_tokens: Some(12),
                    cache_creation_input_tokens: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    total_tokens: Some(333),
                }],
                elapsed_millis: Some(19),
                diagnostics: vec![ProviderDiagnosticView {
                    event_type: "provider.note".to_owned(),
                    disposition: crate::ProviderDiagnosticDispositionView::Informational,
                }],
            },
        };
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![item];
        view.cursor = codepursuit_protocol::EventSequence(1);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("▸ Context compacted"), "{text}");
        assert!(!text.contains("keep the pending work"), "{text}");
        assert_eq!(
            cache
                .expandable_hits()
                .iter()
                .map(|hit| hit.id)
                .collect::<Vec<_>>(),
            vec![44]
        );

        snapshot.expanded_ids.insert(44);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("keep the pending work"), "{text}");
        assert!(text.contains("## Summary"), "{text}");
        assert!(text.contains("Covers 7 entries"), "{text}");
        assert!(text.contains("Provider usage"), "{text}");
        assert!(text.contains("Summary elapsed (local)"), "{text}");
        assert!(text.contains("provider.note"), "{text}");
    }

    #[test]
    fn review_metadata_is_hidden_until_its_own_row_is_expanded() {
        let result = codepursuit_protocol::ToolResult::json(
            serde_json::json!({
                "summary": "Review finding: keep the complete body visible",
                "model_requests": 5,
                "usage": [{"input_tokens": 12, "output_tokens": 7}]
            })
            .to_string(),
            codepursuit_protocol::ToolResultSensitivity::Workspace,
            codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
        )
        .unwrap();
        let item = ProductViewItem {
            ledger_index: 55,
            updated_at: 55,
            content: ProductViewContent::Review(Box::new(crate::ReviewView {
                turn_id: TurnId::new("review-row-turn").unwrap(),
                workspace_id: codepursuit_protocol::WorkspaceId::new("review-test-root").unwrap(),
                target: "worktree".to_owned(),
                task: "review task".to_owned(),
                scope: "worktree".to_owned(),
                resolved_base: Some("abcdef0123456789".to_owned()),
                resolved_head: None,
                branch: None,
                selected_paths: vec!["src/tui.rs".to_owned()],
                child_session_id: codepursuit_protocol::SessionId::new("review-child").unwrap(),
                provider: "fixture".to_owned(),
                model: "fixture-model".to_owned(),
                state: crate::ReviewStateView::Completed,
                result: Some(result),
            })),
        };
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![item];
        view.cursor = codepursuit_protocol::EventSequence(1);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 14)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Review Completed"), "{text}");
        assert!(text.contains("Review finding"), "{text}");
        assert!(!text.contains("requests=5"), "{text}");
        assert!(!text.contains("review-child"), "{text}");
        assert!(text.contains("worktree"), "{text}");
        assert_eq!(
            cache
                .expandable_hits()
                .iter()
                .map(|hit| hit.id)
                .collect::<Vec<_>>(),
            vec![55]
        );

        snapshot.expanded_ids.insert(55);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("requests=5"), "{text}");
        assert!(text.contains("review-child"), "{text}");
    }

    #[test]
    fn compact_local_review_distinguishes_recheck_for_same_child_at_narrow_widths() {
        let child = codepursuit_protocol::SessionId::new("review-child").unwrap();
        let base = "1111111111111111111111111111111111111111";
        let target = format!("base {base} (tracked worktree + untracked)");
        let review = |ledger_index, turn, target: &str, summary| ProductViewItem {
            ledger_index,
            updated_at: ledger_index,
            content: ProductViewContent::Review(Box::new(crate::ReviewView {
                turn_id: TurnId::new(turn).unwrap(),
                workspace_id: codepursuit_protocol::WorkspaceId::new("root").unwrap(),
                target: target.to_owned(),
                task: "review changes".to_owned(),
                scope: "base".to_owned(),
                resolved_base: Some(base.to_owned()),
                resolved_head: None,
                branch: None,
                selected_paths: vec!["src/lib.rs".to_owned()],
                child_session_id: child.clone(),
                provider: "fixture".to_owned(),
                model: "fixture-model".to_owned(),
                state: crate::ReviewStateView::Completed,
                result: Some(
                    codepursuit_protocol::ToolResult::json(
                        serde_json::json!({"summary": summary}).to_string(),
                        ToolResultSensitivity::Workspace,
                        codepursuit_protocol::ToolResultInjectionBoundary::UntrustedExternal,
                    )
                    .unwrap(),
                ),
            })),
        };
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![
            review(
                1,
                "initial-review-turn",
                &target,
                "Finding: retry loses data.",
            ),
            review(
                2,
                "recheck-review-turn",
                &format!("Recheck · {target}"),
                "Finding: timeout is ignored.",
            ),
        ];
        view.cursor = codepursuit_protocol::EventSequence(2);

        for width in [32, 52, 80] {
            let mut cache = TranscriptCache::default();
            cache.sync(&snapshot.view);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 20)).unwrap();
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let rows = terminal
                .backend()
                .buffer()
                .content()
                .chunks(width as usize)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>();
            let headers = rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| row.contains("Review Completed · root").then_some(index))
                .collect::<Vec<_>>();
            assert_eq!(headers.len(), 2, "width {width}: {rows:?}");
            assert!(
                rows[headers[0] + 1].trim_start().starts_with("base "),
                "{rows:?}"
            );
            assert!(
                rows[headers[1] + 1]
                    .trim_start()
                    .starts_with("Recheck · base "),
                "{rows:?}"
            );
            assert!(
                rows[headers[0] + 1..headers[1]]
                    .iter()
                    .any(|row| row.contains("Finding: retry loses data.")),
                "{rows:?}"
            );
            assert!(
                rows[headers[1] + 1..]
                    .iter()
                    .any(|row| row.contains("Finding: timeout is ignored.")),
                "{rows:?}"
            );
            assert_eq!(
                rows.iter()
                    .map(|row| row.trim())
                    .collect::<String>()
                    .matches(base)
                    .count(),
                2,
                "{rows:?}"
            );
        }
    }

    #[test]
    fn branch_review_short_and_full_views_preserve_the_comparison() {
        use codepursuit_protocol::{ReviewBranchTarget, ReviewComparisonMode};

        let head = "1111111111111111111111111111111111111111";
        let tip = "2222222222222222222222222222222222222222";
        let ancestor = "3333333333333333333333333333333333333333";
        for comparison in [ReviewComparisonMode::Exact, ReviewComparisonMode::MergeBase] {
            let baseline = if comparison == ReviewComparisonMode::Exact {
                tip
            } else {
                ancestor
            };
            let label = if comparison == ReviewComparisonMode::Exact {
                "exact"
            } else {
                "merge-base"
            };
            let target = if comparison == ReviewComparisonMode::Exact {
                format!("branch exact: base main ({tip}) -> head topic ({head})")
            } else {
                format!(
                    "branch merge-base: base main ({tip}); baseline {baseline} -> head topic ({head})"
                )
            };
            let item = ProductViewItem {
                ledger_index: 1,
                updated_at: 1,
                content: ProductViewContent::Review(Box::new(crate::ReviewView {
                    turn_id: TurnId::new("branch-review-turn").unwrap(),
                    workspace_id: codepursuit_protocol::WorkspaceId::new("review-root").unwrap(),
                    target: target.clone(),
                    task: "review branches".to_owned(),
                    scope: "branch".to_owned(),
                    resolved_base: Some(baseline.to_owned()),
                    resolved_head: Some(head.to_owned()),
                    branch: Some(ReviewBranchTarget {
                        base_ref: "main".to_owned(),
                        head_ref: "topic".to_owned(),
                        comparison,
                        base_ref_commit: tip.to_owned(),
                    }),
                    selected_paths: vec!["src/lib.rs".to_owned()],
                    child_session_id: codepursuit_protocol::SessionId::new("branch-child").unwrap(),
                    provider: "fixture".to_owned(),
                    model: "fixture-model".to_owned(),
                    state: crate::ReviewStateView::Completed,
                    result: None,
                })),
            };
            let block = project_block((0, &item));
            let compact = compact_review_layout(&block.content, 52)
                .lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                compact.contains(&format!("branch {label} · head topic 111111111111")),
                "{compact}"
            );
            assert!(compact.contains("base main 222222222222"), "{compact}");
            assert_eq!(
                compact.contains("ancestor 333333333333"),
                comparison == ReviewComparisonMode::MergeBase,
                "{compact}"
            );
            assert_eq!(compact.matches("222222222222").count(), 1, "{compact}");
            assert!(!compact.contains("first parent"), "{compact}");
            let full = block_layout(&block.content, &snapshot(&[]), 52, false)
                .lines
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(full.contains(&target), "{full}");
        }
    }

    #[test]
    fn historical_review_shows_short_range_until_expanded_at_52_columns() {
        let head = "1111111111111111111111111111111111111111";
        let base = "2222222222222222222222222222222222222222";
        for parent in [Some(base), None] {
            let target = match parent {
                Some(base) => format!("commit {head} (first parent {base})"),
                None => format!("commit {head} (root; empty tree)"),
            };
            let item = ProductViewItem {
                ledger_index: 55,
                updated_at: 55,
                content: ProductViewContent::Review(Box::new(crate::ReviewView {
                    turn_id: TurnId::new("historical-review-turn").unwrap(),
                    workspace_id: codepursuit_protocol::WorkspaceId::new("review-root").unwrap(),
                    target,
                    task: "review the commit".to_owned(),
                    scope: "commit".to_owned(),
                    resolved_base: parent.map(str::to_owned),
                    resolved_head: Some(head.to_owned()),
                    branch: None,
                    selected_paths: vec!["src/lib.rs".to_owned()],
                    child_session_id: codepursuit_protocol::SessionId::new("review-child").unwrap(),
                    provider: "fixture".to_owned(),
                    model: "fixture-model".to_owned(),
                    state: crate::ReviewStateView::Completed,
                    result: None,
                })),
            };
            let mut snapshot = snapshot(&[]);
            let view = std::sync::Arc::make_mut(&mut snapshot.view);
            view.items = vec![item];
            view.cursor = codepursuit_protocol::EventSequence(1);
            let mut cache = TranscriptCache::default();
            cache.sync(&snapshot.view);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(52, 16)).unwrap();
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            let expected = match parent {
                Some(_) => "commit 111111111111 · first parent 222222222222",
                None => "commit 111111111111 · root",
            };
            assert!(screen.contains(expected), "{screen}");
            assert!(!screen.contains(head), "{screen}");
            assert!(!screen.contains(base), "{screen}");

            snapshot.expanded_ids.insert(55);
            terminal
                .draw(|frame| cache.render(frame, frame.area(), &snapshot))
                .unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            let compact_screen = screen.replace(' ', "");
            assert_eq!(compact_screen.matches(head).count(), 1, "{screen}");
            if parent.is_some() {
                assert_eq!(compact_screen.matches(base).count(), 1, "{screen}");
            } else {
                assert!(compact_screen.contains("root;emptytree"), "{screen}");
            }
        }
    }

    #[test]
    fn completed_activity_folds_without_hiding_running_or_failed_tools() {
        let mut snapshot = snapshot(&["inspect the project"]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        for (index, state) in [
            ToolViewState::Succeeded,
            ToolViewState::Succeeded,
            ToolViewState::Failed,
            ToolViewState::Running,
        ]
        .into_iter()
        .enumerate()
        {
            let mut tool = tool();
            tool.state = state;
            tool.arguments = format!(r#"{{"path":"file-{index}.rs"}}"#);
            if state == ToolViewState::Failed {
                tool.operation = crate::PROCESS_RUN_OPERATION.to_owned();
                tool.arguments = serde_json::json!({
                    "argv": [
                        "python3",
                        "check.py",
                        "--long-argument-that-overflows-the-summary-row"
                    ],
                    "cwd": "."
                })
                .to_string();
                tool.outcome = Some(CanonicalToolOutcome::Effect(
                    codepursuit_protocol::EffectToolOutcome {
                        effect_id: tool.effects[0].effect_id.clone(),
                        outcome: codepursuit_protocol::EffectOutcome::Failed,
                        result: Some(
                            codepursuit_protocol::ToolResult::json(
                                serde_json::json!({
                                    "termination": "exited",
                                    "exit_code": 1,
                                    "stdout": "",
                                    "stderr": "Traceback (most recent call last):\n  File \"check.py\", line 1, in <module>\nAssertionError: expected\n",
                                    "stdout_omitted_bytes": 0,
                                    "stderr_omitted_bytes": 0,
                                })
                                .to_string(),
                                ToolResultSensitivity::Workspace,
                                codepursuit_protocol::ToolResultInjectionBoundary::ToolOutput,
                            )
                            .unwrap(),
                        ),
                    },
                ));
            }
            view.items.push(ProductViewItem {
                ledger_index: index as u64 + 1,
                updated_at: index as u64 + 1,
                content: ProductViewContent::Tool(Box::new(tool)),
            });
        }
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let failed_group = activity_groups(&cache.blocks, false)
            .into_iter()
            .find(|group| {
                group.clone().any(|index| {
                    matches!(
                        &cache.blocks[index].content,
                        TranscriptBlockContent::Tool {
                            state: ToolViewState::Failed,
                            ..
                        }
                    )
                })
            })
            .expect("failed tool has an activity group");
        let narrow = folded_activity_layout(&cache.blocks[failed_group], 45);
        let narrow_text = narrow
            .lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            narrow.lines[0].to_string().contains("failed · Run"),
            "{narrow_text}"
        );
        assert!(narrow_text.contains("stderr: Traceback"), "{narrow_text}");
        assert!(
            narrow_text.contains("stderr: AssertionError: expected"),
            "{narrow_text}"
        );
        assert!(narrow_text.contains("failed"), "{narrow_text}");
        assert!(!narrow_text.contains("0 completed"), "{narrow_text}");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Read files"), "{text}");
        assert!(!text.contains("file-0.rs"), "{text}");
        assert!(!text.contains("completed"), "{text}");
        assert!(
            text.contains("failed") && text.contains("running"),
            "{text}"
        );
        snapshot.expanded_activity = true;
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(!text.contains("completed actions"), "{text}");
        assert!(
            text.contains("Read  file-0.rs  · done") && text.contains("Read  file-1.rs  · done"),
            "{text}"
        );
    }

    #[test]
    fn one_successful_tool_uses_the_same_compact_activity_entry() {
        let mut snapshot = snapshot(&[]);
        let turn = TurnId::new("single-tool-turn").unwrap();
        let attempt = ModelAttemptId::new("single-tool-attempt").unwrap();
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(transcript_tool(
            1,
            &turn,
            &attempt,
            crate::WORKSPACE_READ_OPERATION,
            "src/lib.rs",
            ToolViewState::Succeeded,
        ));
        view.cursor = codepursuit_protocol::EventSequence(1);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Read src/lib.rs"), "{text}");
        assert!(!text.contains("completed"), "{text}");
        assert!(!text.contains("✓"), "{text}");
    }

    #[test]
    fn expanded_activity_keeps_a_header_hit_for_independent_close() {
        let mut snapshot = snapshot(&[]);
        let first_turn = TurnId::new("activity-hit-first").unwrap();
        let second_turn = TurnId::new("activity-hit-second").unwrap();
        let attempt = ModelAttemptId::new("activity-hit-attempt").unwrap();
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![
            transcript_tool(
                11,
                &first_turn,
                &attempt,
                crate::WORKSPACE_READ_OPERATION,
                "first.rs",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                12,
                &second_turn,
                &attempt,
                crate::WORKSPACE_READ_OPERATION,
                "second.rs",
                ToolViewState::Succeeded,
            ),
        ];
        view.cursor = codepursuit_protocol::EventSequence(2);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let hits = cache.expandable_hits().to_vec();
        assert_eq!(hits.len(), 2);
        let first_id = hits[0].id;
        let second_id = hits[1].id;

        snapshot.expanded_ids.insert(first_id);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let expanded_hits = cache.expandable_hits();
        assert_eq!(expanded_hits.len(), 2);
        assert_eq!(expanded_hits[0].id, first_id);
        assert_eq!(expanded_hits[1].id, second_id);

        snapshot.expanded_ids.clear();
        terminal.backend_mut().resize(45, 14);
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        assert_eq!(cache.expandable_hits().len(), 2);
    }

    #[test]
    fn folded_activity_summarizes_adjacent_actions_in_order() {
        use codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 as EDIT;

        let mut snapshot = snapshot(&[]);
        let turn = TurnId::new("folded-activity-turn").unwrap();
        let attempt = ModelAttemptId::new("folded-activity-attempt").unwrap();
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![assistant_item(0, &turn, &attempt, "progress")];
        for (index, (operation, subject)) in [
            (EDIT, "bookmarks.py"),
            (crate::WORKSPACE_READ_OPERATION, "test_search.py"),
            (EDIT, "README\n.md"),
            (EDIT, "bookmarks.py"),
            (crate::WORKSPACE_READ_OPERATION, "bookmarks.py"),
            (EDIT, "README\t.md"),
            (EDIT, "bookmarks.py"),
            (crate::WORKSPACE_READ_OPERATION, "test_search.py"),
            (EDIT, "bookmarks.py"),
            (crate::PROCESS_RUN_OPERATION, "test_search.py"),
        ]
        .into_iter()
        .enumerate()
        {
            view.items.push(transcript_tool(
                index as u64 + 1,
                &turn,
                &attempt,
                operation,
                subject,
                ToolViewState::Succeeded,
            ));
        }
        view.cursor = codepursuit_protocol::EventSequence(11);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let groups = activity_groups(&cache.blocks, false);
        assert_eq!(
            groups[0],
            0..1,
            "assistant prose remains a standalone block"
        );
        assert_eq!(
            groups[1],
            1..11,
            "settled tools remain a compact activity group"
        );
        let folded = folded_activity_layout(&cache.blocks[groups[1].clone()], 200);
        let folded_lines = folded.lines.iter().map(Line::to_string).collect::<Vec<_>>();
        assert_eq!(folded_lines.len(), 1, "a tool run has one bounded summary");
        assert!(
            folded_lines[0].contains("Edited files, read files, and ran commands"),
            "{folded_lines:?}"
        );
        assert!(
            !folded_lines[0].contains("bookmarks.py"),
            "{folded_lines:?}"
        );
        assert!(!folded_lines[0].contains("completed"), "{folded_lines:?}");
        assert!(!folded_lines[0].contains("progress"), "{folded_lines:?}");

        snapshot.expanded_activity = true;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let expanded: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(
            expanded
                .matches("  ✓ Edit  transcript-workspace:bookmarks.py  · done")
                .count(),
            4,
            "all repeated Edit rows remain visible when expanded: {expanded}"
        );
        assert_eq!(
            expanded.matches("  ✓ Read  test_search.py  · done").count(),
            2,
            "all repeated Read rows remain visible when expanded: {expanded}"
        );
        assert_eq!(
            expanded
                .matches("  ✓ Edit  transcript-workspace:README .md  · done")
                .count(),
            2,
            "both distinct raw subjects remain visible when expanded: {expanded}"
        );
        assert!(
            expanded.contains("  ✓ Read  bookmarks.py  · done"),
            "{expanded}"
        );
        assert!(
            expanded.contains("  ✓ Run  test_search.py  · done"),
            "{expanded}"
        );
    }

    #[test]
    fn silent_mixed_tools_fold_only_within_their_turn_and_keep_boundaries_expandable() {
        use codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 as EDIT;

        let mut snapshot = snapshot(&[]);
        let turn_one = TurnId::new("silent-tools-turn-one").unwrap();
        let turn_two = TurnId::new("silent-tools-turn-two").unwrap();
        let attempt_one = ModelAttemptId::new("silent-tools-attempt-one").unwrap();
        let attempt_two = ModelAttemptId::new("silent-tools-attempt-two").unwrap();
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![
            transcript_tool(
                0,
                &turn_one,
                &attempt_one,
                crate::WORKSPACE_READ_OPERATION,
                "turn-one-read",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                1,
                &turn_one,
                &attempt_two,
                EDIT,
                "turn-one-edit",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                2,
                &turn_one,
                &attempt_one,
                crate::PROCESS_RUN_OPERATION,
                "turn-one-run",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                3,
                &turn_one,
                &attempt_two,
                crate::VERIFICATION_RUN_OPERATION,
                "turn-one-verify",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                4,
                &turn_two,
                &attempt_one,
                crate::WORKSPACE_READ_OPERATION,
                "turn-two-read-one",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                5,
                &turn_two,
                &attempt_two,
                crate::WORKSPACE_READ_OPERATION,
                "turn-two-read-two",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                6,
                &turn_two,
                &attempt_two,
                crate::VERIFICATION_RUN_OPERATION,
                "failed-verification",
                ToolViewState::Failed,
            ),
            ProductViewItem {
                ledger_index: 7,
                updated_at: 7,
                content: ProductViewContent::ToolRejected {
                    turn_id: turn_two.clone(),
                    attempt_id: attempt_two.clone(),
                    tool_call_id: ToolCallId::new("rejected-tool").unwrap(),
                    operation: "workspace.patch".to_owned(),
                    arguments: "{}".to_owned(),
                    message: "rejected by policy".to_owned(),
                },
            },
            transcript_tool(
                8,
                &turn_two,
                &attempt_two,
                crate::WORKSPACE_READ_OPERATION,
                "pending-read",
                ToolViewState::Pending,
            ),
            transcript_tool(
                9,
                &turn_two,
                &attempt_two,
                crate::PROCESS_RUN_OPERATION,
                "running-command",
                ToolViewState::Running,
            ),
            transcript_tool(
                10,
                &turn_two,
                &attempt_two,
                crate::VERIFICATION_RUN_OPERATION,
                "approval-verification",
                ToolViewState::ApprovalPending,
            ),
            assistant_item(11, &turn_two, &attempt_two, "FINAL ANSWER"),
        ];
        view.cursor = codepursuit_protocol::EventSequence(12);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        assert_eq!(
            activity_groups(&cache.blocks, false),
            vec![0..4, 4..6, 6..7, 7..8, 8..9, 9..10, 10..11, 11..12]
        );

        let first = folded_activity_layout(&cache.blocks[0..4], 200);
        let first_text = first.lines[0].to_string();
        assert!(
            first_text.contains("Read files, edited files, ran commands, and ran verification"),
            "{first_text}"
        );
        let reads = folded_activity_layout(&cache.blocks[4..6], 200);
        assert!(reads.lines[0].to_string().contains("Read files"));
        assert!(!reads.lines[0].to_string().contains("turn-two-read-one"));

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 80)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let collapsed: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            collapsed.contains("Read files, edited files, ran commands, and ran verification"),
            "{collapsed}"
        );
        assert!(collapsed.contains("Read files"), "{collapsed}");
        assert!(!collapsed.contains("Activity"), "{collapsed}");
        assert!(!collapsed.contains("Explored"), "{collapsed}");
        assert!(!collapsed.contains("completed"), "{collapsed}");
        assert!(collapsed.contains("failed"), "{collapsed}");
        assert!(collapsed.contains("not executed"), "{collapsed}");
        assert!(collapsed.contains("pending"), "{collapsed}");
        assert!(collapsed.contains("running"), "{collapsed}");
        assert!(collapsed.contains("approval required"), "{collapsed}");
        assert!(collapsed.contains("FINAL ANSWER"), "{collapsed}");

        snapshot.expanded_activity = true;
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let expanded: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(!expanded.contains("completed actions"), "{expanded}");
        for subject in [
            "turn-one-read",
            "turn-one-edit",
            "turn-one-run",
            "turn-one-verify",
            "turn-two-read-one",
            "turn-two-read-two",
            "failed-verification",
            "rejected by policy",
            "pending-read",
            "running-command",
            "approval-verification",
            "FINAL ANSWER",
        ] {
            assert!(expanded.contains(subject), "{subject}: {expanded}");
        }
    }

    #[test]
    fn assistant_progress_stays_readable_around_compact_tool_activity() {
        let mut snapshot = snapshot(&[]);
        let turn = TurnId::new("activity-turn").unwrap();
        let attempt_one = ModelAttemptId::new("activity-attempt-one").unwrap();
        let attempt_two = ModelAttemptId::new("activity-attempt-two").unwrap();
        let failed_attempt = ModelAttemptId::new("activity-failed-attempt").unwrap();
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items = vec![
            assistant_item(
                0,
                &turn,
                &attempt_one,
                "INTERIM ONE ORIGINAL PROGRESS [src/main.rs](src/main.rs#L12)",
            ),
            transcript_tool(
                1,
                &turn,
                &attempt_one,
                crate::WORKSPACE_READ_OPERATION,
                "src/lib.rs",
                ToolViewState::Succeeded,
            ),
            transcript_tool(
                2,
                &turn,
                &attempt_one,
                codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1,
                "src/lib.rs",
                ToolViewState::Succeeded,
            ),
            assistant_item(
                3,
                &turn,
                &attempt_two,
                "INTERIM TWO FULL ORIGINAL\n\nThe comparison confirms the existing behavior, and the repair keeps the same base and the independent answer sequence intact.\n\n- preserve the original source order\n- keep each update in the saved transcript",
            ),
            transcript_tool(
                4,
                &turn,
                &attempt_two,
                crate::WORKSPACE_READ_OPERATION,
                "src/lib.rs",
                ToolViewState::Succeeded,
            ),
            assistant_item(5, &turn, &attempt_two, "FINAL ORIGINAL ANSWER\nall details"),
            ProductViewItem {
                ledger_index: 6,
                updated_at: 6,
                content: ProductViewContent::User {
                    turn_id: TurnId::new("next-turn").unwrap(),
                    text: "next request".to_owned(),
                    attachments: vec![],
                },
            },
            assistant_item(
                7,
                &TurnId::new("next-turn").unwrap(),
                &failed_attempt,
                "PROGRESS BEFORE FAILURE",
            ),
            transcript_tool(
                8,
                &TurnId::new("next-turn").unwrap(),
                &failed_attempt,
                crate::WORKSPACE_READ_OPERATION,
                "failed.rs",
                ToolViewState::Failed,
            ),
            transcript_tool(
                9,
                &TurnId::new("next-turn").unwrap(),
                &failed_attempt,
                crate::WORKSPACE_READ_OPERATION,
                "approval.rs",
                ToolViewState::ApprovalPending,
            ),
        ];
        view.cursor = codepursuit_protocol::EventSequence(10);

        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        assert_eq!(
            activity_groups(&cache.blocks, false),
            vec![0..1, 1..3, 3..4, 4..5, 5..6, 6..7, 7..8, 8..9, 9..10,]
        );

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let collapsed: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            collapsed.contains("Read files and edited files"),
            "{collapsed}"
        );
        assert!(!collapsed.contains("Activity"), "{collapsed}");
        assert!(!collapsed.contains("completed"), "{collapsed}");
        assert!(
            collapsed.contains("INTERIM TWO FULL ORIGINAL"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("independent answer sequence intact"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("preserve the original source order"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("keep each update in the saved transcript"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("INTERIM ONE ORIGINAL PROGRESS"),
            "{collapsed}"
        );
        assert!(collapsed.contains("FINAL ORIGINAL ANSWER"), "{collapsed}");
        assert!(
            !collapsed.contains("CodePursuit"),
            "assistant prose has no per-message brand header: {collapsed}"
        );
        let rendered_rows = (0..40u16)
            .map(|row| {
                (0..100u16)
                    .map(|column| {
                        terminal
                            .backend()
                            .buffer()
                            .cell((column, row))
                            .unwrap()
                            .symbol()
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let source_row = rendered_rows
            .iter()
            .position(|row| row.contains("src/main.rs"))
            .expect("the assistant source link is visible");
        let source_link = cache
            .visible_links()
            .iter()
            .find(|link| link.target.as_ref() == "src/main.rs#L12")
            .expect("assistant source link retains its hit area");
        assert_eq!(source_link.area.y as usize, source_row);
        assert!(
            collapsed.contains("failed") && collapsed.contains("approval required"),
            "{collapsed}"
        );
        let first_progress = collapsed.find("INTERIM ONE ORIGINAL PROGRESS").unwrap();
        let first_actions = collapsed.find("Read files and edited files").unwrap();
        let second_progress = collapsed.find("INTERIM TWO FULL ORIGINAL").unwrap();
        let second_actions = collapsed.rfind("Read src/lib.rs").unwrap();
        let final_answer = collapsed.find("FINAL ORIGINAL ANSWER").unwrap();
        assert!(
            first_progress < first_actions
                && first_actions < second_progress
                && second_progress < second_actions
                && second_actions < final_answer,
            "assistant and tool chronology changed: {collapsed}"
        );

        snapshot.expanded_activity = true;
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let expanded: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            expanded.contains("INTERIM ONE ORIGINAL PROGRESS"),
            "{expanded}"
        );
        assert!(
            expanded.contains("independent answer sequence intact"),
            "{expanded}"
        );
        assert!(
            expanded.contains("preserve the original source order"),
            "{expanded}"
        );
        assert!(
            expanded.contains("keep each update in the saved transcript"),
            "{expanded}"
        );
        assert!(expanded.contains("FINAL ORIGINAL ANSWER"), "{expanded}");
        assert!(
            expanded.contains("failed") && expanded.contains("approval required"),
            "{expanded}"
        );
    }

    fn assistant_item(
        index: u64,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        text: &str,
    ) -> ProductViewItem {
        ProductViewItem {
            ledger_index: index,
            updated_at: index,
            content: ProductViewContent::Assistant {
                turn_id: turn_id.clone(),
                attempt_id: attempt_id.clone(),
                assistant_item_id: codepursuit_protocol::AssistantItemId::new(format!(
                    "assistant-{index}"
                ))
                .unwrap(),
                text: text.to_owned(),
            },
        }
    }

    fn transcript_tool(
        index: u64,
        turn_id: &TurnId,
        attempt_id: &ModelAttemptId,
        operation: &str,
        path: &str,
        state: ToolViewState,
    ) -> ProductViewItem {
        let mut tool = tool();
        tool.turn_id = turn_id.clone();
        tool.attempt_id = attempt_id.clone();
        tool.tool_call_id = ToolCallId::new(format!("tool-{index}")).unwrap();
        tool.operation = operation.to_owned();
        tool.arguments = serde_json::json!({"path": path}).to_string();
        tool.resources = if operation == codepursuit_core::MANAGED_MUTATION_OPERATION_NAME_V1 {
            vec![format!(
                "workspace:transcript-workspace:{path}:managed-write"
            )]
        } else {
            vec![format!("workspace:transcript-workspace:{path}:read")]
        };
        tool.state = state;
        ProductViewItem {
            ledger_index: index,
            updated_at: index,
            content: ProductViewContent::Tool(Box::new(tool)),
        }
    }

    #[test]
    fn compaction_summary_is_hidden_but_stopped_normal_preview_remains() {
        let mut compaction = snapshot(&[]);
        let compaction_attempt = ModelAttemptId::new("compaction-preview").unwrap();
        let view = std::sync::Arc::make_mut(&mut compaction.view);
        view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("compaction-turn").unwrap(),
            state: crate::SnapshotTurnState::Interrupted,
            pending_approvals: vec![],
            pending_interaction: None,
        });
        view.last_context = Some(crate::ContextWindowView {
            attempt_id: compaction_attempt.clone(),
            kind: crate::ContextDispatchKindView::Compaction,
            active: false,
            compiled_bytes: 200_000,
            image_bytes: 0,
            budget_bytes: 262_144,
            budget_assessment: None,
            usage: vec![],
        });
        compaction.live = Some(std::sync::Arc::new(ProviderLiveSignal::new(
            compaction_attempt.clone(),
            "INTERNAL COMPACTION SUMMARY".to_owned(),
            String::new(),
            vec![],
        )));
        compaction.provider_activity = Some(ProviderActivity::new(compaction_attempt));

        let mut cache = TranscriptCache::default();
        cache.sync(&compaction.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 16)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &compaction))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(!text.contains("INTERNAL COMPACTION SUMMARY"), "{text}");
        assert!(!text.contains("unfinished response"), "{text}");

        let mut normal = compaction.clone();
        let normal_attempt = ModelAttemptId::new("normal-preview").unwrap();
        let view = std::sync::Arc::make_mut(&mut normal.view);
        view.last_context = Some(crate::ContextWindowView {
            attempt_id: normal_attempt.clone(),
            kind: crate::ContextDispatchKindView::Turn,
            active: false,
            compiled_bytes: 128,
            image_bytes: 0,
            budget_bytes: 256,
            budget_assessment: None,
            usage: vec![],
        });
        normal.live = Some(std::sync::Arc::new(ProviderLiveSignal::new(
            normal_attempt.clone(),
            "NORMAL UNFINISHED RESPONSE".to_owned(),
            String::new(),
            vec![],
        )));
        normal.provider_activity = Some(ProviderActivity::new(normal_attempt));
        let mut normal_cache = TranscriptCache::default();
        normal_cache.sync(&normal.view);
        terminal
            .draw(|frame| normal_cache.render(frame, frame.area(), &normal))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("NORMAL UNFINISHED RESPONSE"), "{text}");
        assert!(text.contains("unfinished response"), "{text}");
    }

    #[test]
    fn rejected_response_preview_is_not_described_as_unfinished() {
        let mut snapshot = snapshot(&[]);
        let attempt_id = ModelAttemptId::new("capacity-preview").unwrap();
        std::sync::Arc::make_mut(&mut snapshot.view).current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: attempt_id.clone(),
            outcome: Some(crate::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: Some(
                codepursuit_core::ResponseRejection::ReplayCapacityExceeded {
                    actual_bytes: 262_699,
                    limit_bytes: 262_144,
                },
            ),
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        let live = ProviderLiveSignal::new(
            attempt_id,
            "public preview".to_owned(),
            String::new(),
            Vec::new(),
        );
        let text = live_lines(
            &live,
            LivePresentation::for_snapshot(&live, &snapshot),
            100,
            None,
            &mut markdown::CodeHighlights::default(),
        )
        .0
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        assert!(text.contains("response was not accepted locally"), "{text}");
        assert!(!text.contains("unfinished response"), "{text}");
        assert!(text.contains("public preview"), "{text}");

        let activity = provider_activity_lines(true, true)
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            activity.contains("Response was not accepted locally"),
            "{activity}"
        );
        assert!(!activity.contains("Unfinished"), "{activity}");
    }

    #[test]
    fn provider_activity_phase_stays_in_the_header_without_a_transcript_row() {
        let attempt_id = ModelAttemptId::new("activity-attempt").unwrap();
        let mut activity = ProviderActivity::new(attempt_id);
        let mut snapshot = snapshot(&[]);
        std::sync::Arc::make_mut(&mut snapshot.view).runtime.turn =
            Some(crate::interface::TurnSnapshot {
                turn_id: TurnId::new("activity-turn").unwrap(),
                state: crate::SnapshotTurnState::Active,
                pending_approvals: Vec::new(),
                pending_interaction: None,
            });
        snapshot.provider_activity = Some(activity.clone());
        assert_eq!(super::super::phase(&snapshot).0, "Waiting for response");
        assert!(provider_activity_lines(false, false).is_empty());

        activity.stage = ProviderActivityStage::ReceivingResponse;
        snapshot.provider_activity = Some(activity.clone());
        assert_eq!(super::super::phase(&snapshot).0, "Receiving response");
        assert!(provider_activity_lines(false, false).is_empty());

        let mut running_snapshot = snapshot.clone();
        let mut running_tool = tool();
        running_tool.attempt_id = activity.attempt_id.clone();
        running_tool.state = ToolViewState::Running;
        std::sync::Arc::make_mut(&mut running_snapshot.view)
            .items
            .push(ProductViewItem {
                ledger_index: 1,
                updated_at: 1,
                content: ProductViewContent::Tool(Box::new(running_tool)),
            });
        std::sync::Arc::make_mut(&mut running_snapshot.view).current_attempt =
            Some(crate::AttemptView {
                actual_service_tier: None,
                actual_speed: None,
                attempt_id: activity.attempt_id.clone(),
                outcome: None,
                terminal_cause: None,
                retry_at_unix_ms: None,
                retry_not_before_unix_ms: None,
                dispatch_not_started: None,
                response_rejection: None,
                usage: Vec::new(),
                diagnostics: Vec::new(),
            });
        assert_eq!(super::super::phase(&running_snapshot).0, "Running tool");
        assert!(provider_activity_lines(false, false).is_empty());
        assert!(provider_activity_lines(true, false).iter().any(|line| {
            line.to_string()
                .contains("Unfinished response is not saved")
        }));

        // Approval can clear the provider activity before a process emits its
        // first byte. The canonical tool state still identifies the phase;
        // this must not create a new provider-request timer.
        let mut approved_process_snapshot = running_snapshot;
        approved_process_snapshot.provider_activity = None;
        let approved_view = std::sync::Arc::make_mut(&mut approved_process_snapshot.view);
        approved_view.current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: activity.attempt_id.clone(),
            outcome: Some(crate::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: vec![],
            diagnostics: vec![],
        });
        approved_view.runtime.turn = Some(crate::interface::TurnSnapshot {
            turn_id: TurnId::new("turn").unwrap(),
            state: crate::interface::SnapshotTurnState::Active,
            pending_approvals: vec![],
            pending_interaction: None,
        });
        assert_eq!(
            super::super::phase(&approved_process_snapshot).0,
            "Running tool"
        );
    }

    #[test]
    fn rendering_long_history_reuses_layout_and_draws_the_actual_tail() {
        let input = "historical line\n".repeat(70_000) + "VISIBLE TAIL";
        let mut snapshot = snapshot(&[&input]);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("VISIBLE TAIL"), "{text}");
        let lines = cache.blocks[0].layout.as_ref().unwrap().lines.as_ptr();
        snapshot.input = std::sync::Arc::new("editing the next prompt".to_owned());
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        assert_eq!(
            cache.blocks[0].layout.as_ref().unwrap().lines.as_ptr(),
            lines
        );

        snapshot.scroll_back = 10;
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let anchored = terminal.backend().buffer().clone();
        snapshot.live = Some(std::sync::Arc::new(ProviderLiveSignal::new(
            ModelAttemptId::new("live-attempt").unwrap(),
            "new live output with wrapped words ".repeat(30),
            String::new(),
            vec![],
        )));
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        assert_eq!(terminal.backend().buffer(), &anchored);
    }

    #[test]
    fn live_process_output_belongs_to_the_current_attempt_not_an_old_reused_tool_id() {
        let mut snapshot = snapshot(&[]);
        let old_tool = tool();
        let mut current_tool = old_tool.clone();
        current_tool.attempt_id = ModelAttemptId::new("new-attempt").unwrap();
        std::sync::Arc::make_mut(&mut snapshot.view).current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: current_tool.attempt_id.clone(),
            outcome: None,
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: vec![],
            diagnostics: vec![],
        });
        snapshot.process_live = Some(crate::owner::ProcessLiveOutput {
            owner: crate::owner::ProcessOutputOwner::Tool(current_tool.tool_call_id.clone()),
            stdout: "current process".to_owned(),
            stderr: String::new(),
            stdout_omitted_bytes: 0,
            stderr_omitted_bytes: 0,
        });
        assert!(super::super::process_output_for_tool(&snapshot, &old_tool).is_none());
        assert!(super::super::process_output_for_tool(&snapshot, &current_tool).is_some());
    }

    #[test]
    fn process_live_tail_survives_updates_until_its_tool_finishes() {
        let attempt_id = ModelAttemptId::new("live-process-attempt").unwrap();
        let tool_call_id = ToolCallId::new("live-process-call").unwrap();
        let mut snapshot = snapshot(&[]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.current_attempt = Some(crate::AttemptView {
            actual_service_tier: None,
            actual_speed: None,
            attempt_id: attempt_id.clone(),
            // A provider attempt can be completed while its yielded tool call
            // is still running and streaming process output.
            outcome: Some(crate::ModelAttemptOutcomeView::Completed),
            terminal_cause: None,
            retry_at_unix_ms: None,
            retry_not_before_unix_ms: None,
            dispatch_not_started: None,
            response_rejection: None,
            usage: Vec::new(),
            diagnostics: Vec::new(),
        });
        let mut running_tool = tool();
        running_tool.attempt_id = attempt_id;
        running_tool.tool_call_id = tool_call_id.clone();
        running_tool.state = ToolViewState::Running;
        view.items.push(ProductViewItem {
            ledger_index: 0,
            updated_at: 0,
            content: ProductViewContent::Tool(Box::new(running_tool)),
        });
        let output = crate::owner::ProcessLiveOutput {
            owner: crate::owner::ProcessOutputOwner::Tool(tool_call_id),
            stdout: "recent stdout".to_owned(),
            stderr: String::new(),
            stdout_omitted_bytes: 0,
            stderr_omitted_bytes: 0,
        };

        assert!(crate::tui::process_output_is_active(
            &snapshot.view,
            &output
        ));
        let ProductViewContent::Tool(tool) =
            &mut std::sync::Arc::make_mut(&mut snapshot.view).items[0].content
        else {
            unreachable!()
        };
        tool.state = ToolViewState::Succeeded;
        assert!(!crate::tui::process_output_is_active(
            &snapshot.view,
            &output
        ));
    }

    #[test]
    fn tool_state_changes_invalidate_only_the_changed_block() {
        let mut snapshot = snapshot(&["existing message"]);
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        view.items.push(ProductViewItem {
            ledger_index: 1,
            updated_at: 1,
            content: ProductViewContent::Tool(Box::new(tool())),
        });
        view.cursor = codepursuit_protocol::EventSequence(2);
        let mut cache = TranscriptCache::default();
        cache.sync(&snapshot.view);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 8)).unwrap();
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let stable_lines = cache.blocks[0].layout.as_ref().unwrap().lines.as_ptr();
        let view = std::sync::Arc::make_mut(&mut snapshot.view);
        let ProductViewContent::Tool(tool) = &mut view.items[1].content else {
            unreachable!()
        };
        tool.state = ToolViewState::Running;
        view.cursor = codepursuit_protocol::EventSequence(3);
        cache.sync(&snapshot.view);
        assert_eq!(
            cache.blocks[0].layout.as_ref().unwrap().lines.as_ptr(),
            stable_lines
        );
        assert!(cache.blocks[1].layout.is_none());
        terminal
            .draw(|frame| cache.render(frame, frame.area(), &snapshot))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("running"), "{text}");
    }

    fn tool() -> ToolView {
        ToolView {
            turn_id: TurnId::new("turn".to_owned()).unwrap(),
            attempt_id: ModelAttemptId::new("attempt".to_owned()).unwrap(),
            tool_call_id: ToolCallId::new("tool".to_owned()).unwrap(),
            intent_digest: "sha256:intent".to_owned(),
            principal_kind: ToolPrincipalKindView::Builtin,
            principal_id: codepursuit_core::BUILTIN_TOOL_PRINCIPAL_ID_V1.to_owned(),
            operation: "workspace.read".to_owned(),
            arguments: r#"{"path":"README.md"}"#.to_owned(),
            resources: vec!["workspace:transcript-workspace:README.md:read".to_owned()],
            egress_destinations: Vec::new(),
            effects: vec![ToolEffectView {
                effect_id: EffectId::new("effect".to_owned()).unwrap(),
                recovery: EffectRecoveryView::SafeRetry,
            }],
            approval: None,
            state: ToolViewState::Pending,
            outcome: None,
        }
    }
}
