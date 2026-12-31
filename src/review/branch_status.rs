use crate::changes::{ResolvedBranchComparison, resolve_branch_comparison};
use crate::terminal_text::terminal_text;
use codepursuit_platform::{ManagedWorkspace, ProcessCancellation};
use codepursuit_protocol::{ReviewBranchTarget, ReviewComparisonMode, ReviewStartedPayload};
use std::io;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BranchReviewStatus {
    pub(crate) available: bool,
    pub(crate) lines: Vec<String>,
}

pub(crate) fn branch_review_status(
    workspace: &ManagedWorkspace,
    original: &ReviewStartedPayload,
    cancellation: &ProcessCancellation,
) -> io::Result<BranchReviewStatus> {
    if original.scope != "branch" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "review status requires an original branch review",
        ));
    }
    let branch = original.branch.as_ref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "branch review has no branch target",
        )
    })?;
    let baseline = original.resolved_base.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "branch review has no saved baseline",
        )
    })?;
    let head = original.resolved_head.as_deref().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "branch review has no saved head",
        )
    })?;
    if workspace.binding().workspace_id() != &original.workspace_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "branch review status requires the original Workspace",
        ));
    }
    if cancellation.is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "branch review status cancelled",
        ));
    }

    let result = resolve_branch_comparison(
        workspace,
        &branch.head_ref,
        &branch.base_ref,
        branch.comparison,
        cancellation,
    );
    match result {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Err(error),
        Err(error) if cancellation.is_cancelled() => {
            Err(io::Error::new(io::ErrorKind::Interrupted, error))
        }
        result => Ok(format_branch_review_status(
            original, branch, baseline, head, result,
        )),
    }
}

fn format_branch_review_status(
    original: &ReviewStartedPayload,
    branch: &ReviewBranchTarget,
    baseline: &str,
    head: &str,
    result: io::Result<ResolvedBranchComparison>,
) -> BranchReviewStatus {
    let (current, reason) = match result {
        Ok(current) => (Some(current), None),
        Err(error) => (None, Some(error)),
    };
    let state = match &current {
        Some(current) if current.baseline == baseline && current.head == head => "unchanged",
        Some(_) => "changed",
        None => "unavailable",
    };
    let mode = match branch.comparison {
        ReviewComparisonMode::Exact => "exact",
        ReviewComparisonMode::MergeBase => "merge-base",
    };
    let mut lines = vec![
        format!("Branch comparison {state}"),
        format!(
            "Workspace: {}",
            terminal_text(original.workspace_id.as_str())
        ),
        format!(
            "Child: {}",
            terminal_text(original.child_session_id.as_str())
        ),
        format!("Comparison: {mode}"),
        format!("Base ref: {}", terminal_text(&branch.base_ref)),
        format!("Head ref: {}", terminal_text(&branch.head_ref)),
    ];
    if current
        .as_ref()
        .is_some_and(|current| current.base_ref_commit != branch.base_ref_commit)
    {
        lines.push("Base ref moved".to_owned());
    }

    append_commit_lines(
        &mut lines,
        "Baseline",
        baseline,
        current.as_ref().map(|current| current.baseline.as_str()),
    );
    append_commit_lines(
        &mut lines,
        "Head",
        head,
        current.as_ref().map(|current| current.head.as_str()),
    );
    append_commit_lines(
        &mut lines,
        "Base ref commit",
        &branch.base_ref_commit,
        current
            .as_ref()
            .map(|current| current.base_ref_commit.as_str()),
    );
    if let Some(reason) = reason {
        lines.push(format!("Reason: {}", terminal_text(&reason.to_string())));
    }
    BranchReviewStatus {
        available: current.is_some(),
        lines,
    }
}

fn append_commit_lines(lines: &mut Vec<String>, role: &str, saved: &str, current: Option<&str>) {
    match current {
        Some(current) if current == saved => {
            lines.push(format!("{role} (saved/current): {}", terminal_text(saved)));
        }
        Some(current) => {
            lines.push(format!("{role} (saved): {}", terminal_text(saved)));
            lines.push(format!("{role} (current): {}", terminal_text(current)));
        }
        None => lines.push(format!("{role} (saved): {}", terminal_text(saved))),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::original_review;
    use super::*;
    use crate::changes::ChangeScope;
    use codepursuit_protocol::WorkspaceId;

    fn original(comparison: ReviewComparisonMode) -> ReviewStartedPayload {
        original_review(
            ChangeScope::Branch {
                head: "topic".to_owned(),
                base: "main".to_owned(),
                comparison,
            },
            &[],
        )
    }

    fn current(original: &ReviewStartedPayload) -> ResolvedBranchComparison {
        ResolvedBranchComparison {
            baseline: original.resolved_base.clone().unwrap(),
            head: original.resolved_head.clone().unwrap(),
            base_ref_commit: original.branch.as_ref().unwrap().base_ref_commit.clone(),
        }
    }

    fn render(
        original: &ReviewStartedPayload,
        result: io::Result<ResolvedBranchComparison>,
    ) -> BranchReviewStatus {
        format_branch_review_status(
            original,
            original.branch.as_ref().unwrap(),
            original.resolved_base.as_deref().unwrap(),
            original.resolved_head.as_deref().unwrap(),
            result,
        )
    }

    #[test]
    fn effective_endpoints_determine_status_and_use_fixed_line_groups() {
        let moved = "123456789abcdef0123456789abcdef012345678";
        for mode in [ReviewComparisonMode::Exact, ReviewComparisonMode::MergeBase] {
            let original = original(mode);
            let baseline = original.resolved_base.as_deref().unwrap();
            let head = original.resolved_head.as_deref().unwrap();
            let base_tip = &original.branch.as_ref().unwrap().base_ref_commit;
            let status = render(&original, Ok(current(&original)));
            assert!(status.available);
            assert_eq!(status.lines[0], "Branch comparison unchanged");
            assert_eq!(
                status.lines[6..],
                [
                    format!("Baseline (saved/current): {baseline}"),
                    format!("Head (saved/current): {head}"),
                    format!("Base ref commit (saved/current): {base_tip}"),
                ]
            );

            let mut head_moved = current(&original);
            head_moved.head = moved.to_owned();
            let status = render(&original, Ok(head_moved));
            assert!(status.available);
            assert_eq!(status.lines[0], "Branch comparison changed");
            assert_eq!(
                status.lines[6..],
                [
                    format!("Baseline (saved/current): {baseline}"),
                    format!("Head (saved): {head}"),
                    format!("Head (current): {moved}"),
                    format!("Base ref commit (saved/current): {base_tip}"),
                ]
            );

            let mut baseline_moved = current(&original);
            baseline_moved.baseline = moved.to_owned();
            baseline_moved.base_ref_commit = moved.to_owned();
            let status = render(&original, Ok(baseline_moved));
            assert!(status.available);
            assert_eq!(status.lines[0], "Branch comparison changed");
            assert_eq!(status.lines[6], "Base ref moved");
            assert_eq!(status.lines[7], format!("Baseline (saved): {baseline}"));
            assert_eq!(status.lines[8], format!("Baseline (current): {moved}"));
            assert_eq!(status.lines[9], format!("Head (saved/current): {head}"));
        }

        let original = original(ReviewComparisonMode::MergeBase);
        let mut base_tip_moved = current(&original);
        base_tip_moved.base_ref_commit = moved.to_owned();
        let status = render(&original, Ok(base_tip_moved));
        assert!(status.available);
        assert_eq!(status.lines[0], "Branch comparison unchanged");
        assert_eq!(status.lines[6], "Base ref moved");
        assert_eq!(
            status.lines[7..],
            [
                format!(
                    "Baseline (saved/current): {}",
                    original.resolved_base.unwrap()
                ),
                format!("Head (saved/current): {}", original.resolved_head.unwrap()),
                format!(
                    "Base ref commit (saved): {}",
                    original.branch.unwrap().base_ref_commit
                ),
                format!("Base ref commit (current): {moved}"),
            ]
        );
    }

    #[test]
    fn unavailable_retains_saved_endpoints_and_actual_reason() {
        let mut original = original(ReviewComparisonMode::MergeBase);
        original.branch.as_mut().unwrap().head_ref = "topic\u{1b}[2J".to_owned();
        let error = io::Error::other("Git merge-base failed: missing\u{1b}[2J");
        let status = render(&original, Err(error));
        assert!(!status.available);
        assert_eq!(status.lines[0], "Branch comparison unavailable");
        assert_eq!(status.lines[5], "Head ref: topic\\u{001B}[2J");
        assert_eq!(
            status.lines[6..],
            [
                format!("Baseline (saved): {}", original.resolved_base.unwrap()),
                format!("Head (saved): {}", original.resolved_head.unwrap()),
                format!(
                    "Base ref commit (saved): {}",
                    original.branch.unwrap().base_ref_commit
                ),
                "Reason: Git merge-base failed: missing\\u{001B}[2J".to_owned(),
            ]
        );
    }

    #[test]
    fn wrapper_rejects_non_branch_and_wrong_workspace_and_propagates_cancellation() {
        let root = tempfile::tempdir().unwrap();
        let original = original(ReviewComparisonMode::Exact);
        let workspace = ManagedWorkspace::open(root.path(), original.workspace_id.clone()).unwrap();
        let cancellation = ProcessCancellation::default();

        let mut non_branch = original.clone();
        non_branch.scope = "commit".to_owned();
        non_branch.branch = None;
        let error = branch_review_status(&workspace, &non_branch, &cancellation).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("original branch review"));

        let other =
            ManagedWorkspace::open(root.path(), WorkspaceId::new("other-root").unwrap()).unwrap();
        let error = branch_review_status(&other, &original, &cancellation).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("original Workspace"));

        cancellation.cancel();
        let error = branch_review_status(&workspace, &original, &cancellation).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
