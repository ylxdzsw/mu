use crate::config::Config;
use crate::provider::{Message, UserContent};
use crate::store::{CompactionMode, CompactionTrigger};

pub const EMERGENCY_OUTPUT_UNAVAILABLE: &str =
    "[Bash output unavailable during emergency compaction.]";

const COMMON_PROMPT: &str = "\
We are replacing the current model context. Produce only a self-contained Markdown \
summary for the next context. Do not address the user and do not continue the task yet. \
Do not repeat or summarize instructions from the AGENTS.md blocks in the system \
prompt; they will be supplied again in the new context.

Use these sections, omitting only sections with no useful content:
- `## Purpose and current request`
- `## Constraints and acceptance criteria`
- `## Progress`
- `## Artifacts and current state`
- `## Important findings`
- `## Failed approaches`
- `## Pending work`
- `## Recovery references`

You may add `## Notes` as a catch-all for important material that fits nowhere else.";

pub fn compaction_prompt(mode: CompactionMode, focus: Option<&str>) -> UserContent {
    let mode_prompt = match mode {
        CompactionMode::AwaitUser => {
            "\
This is an out-of-turn checkpoint. Summarize the completed conversation state and open \
threads, then stop."
        }
        CompactionMode::ContinueTurn => {
            "\
This is an in-turn checkpoint that will be continued immediately. Include a final \
`## Immediate next step` section as the last section, telling the next instance to \
continue the unfinished request without waiting for the user."
        }
    };
    let focus = focus
        .map(|focus| format!("\n\nAdditional focus from the user:\n{focus}"))
        .unwrap_or_default();
    format!("{COMMON_PROMPT}\n\n{mode_prompt}{focus}").into()
}

pub fn checkpoint(summary: &str, mode: CompactionMode, epoch: u64) -> String {
    format!(
        "<session_checkpoint mode=\"{}\" epoch=\"{epoch}\">\n{summary}\n</session_checkpoint>",
        mode.as_str()
    )
}

pub fn soft_compaction_threshold(context_window: u64, soft_fraction: f64) -> u64 {
    fraction_threshold(context_window, soft_fraction)
}

pub fn hard_compaction_threshold(
    context_window: u64,
    hard_fraction: f64,
    hard_headroom_tokens: u64,
) -> u64 {
    let fraction_threshold = fraction_threshold(context_window, hard_fraction);
    let fixed_headroom_threshold = context_window.saturating_sub(hard_headroom_tokens);
    fraction_threshold.min(fixed_headroom_threshold)
}

fn fraction_threshold(context_window: u64, fraction: f64) -> u64 {
    let product = context_window as f64 * fraction;
    let integer = product.round();
    let tolerance = f64::EPSILON * product.abs().max(1.0) * 4.0;
    if (product - integer).abs() <= tolerance {
        integer as u64
    } else {
        product.floor() as u64
    }
}

pub fn should_compact(
    config: &Config,
    trigger: CompactionTrigger,
    context_tokens: u64,
    context_window: Option<u64>,
) -> bool {
    if !config.compaction.enabled {
        return false;
    }
    context_window.is_some_and(|window| match trigger {
        CompactionTrigger::Soft => {
            context_tokens > soft_compaction_threshold(window, config.compaction.soft_fraction)
        }
        CompactionTrigger::Hard => {
            context_tokens
                > hard_compaction_threshold(
                    window,
                    config.compaction.hard_fraction,
                    config.compaction.hard_headroom_tokens,
                )
        }
        CompactionTrigger::Emergency | CompactionTrigger::Manual => true,
    })
}

pub fn emergency_projection(
    mut projected: Vec<Message>,
    headroom_tokens: u64,
    preserved_message: Option<usize>,
) -> (Vec<Message>, Vec<usize>) {
    let mut saved_tokens = 0u64;
    let mut elided = Vec::new();
    for (index, message) in projected.iter_mut().enumerate() {
        if saved_tokens >= headroom_tokens {
            break;
        }
        if Some(index) == preserved_message {
            continue;
        }
        let before = message.approx_tokens();
        let Message::Tool {
            content,
            attachments,
            ..
        } = message
        else {
            continue;
        };
        // Parallel results may contain media not yet seen by the model.
        if !attachments.is_empty() || content == EMERGENCY_OUTPUT_UNAVAILABLE {
            continue;
        }
        *content = EMERGENCY_OUTPUT_UNAVAILABLE.into();
        let after = message.approx_tokens();
        saved_tokens = saved_tokens.saturating_add(before.saturating_sub(after));
        elided.push(index);
    }
    (projected, elided)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_math_preserves_fixed_headroom() {
        assert_eq!(hard_compaction_threshold(200_000, 0.90, 32_000), 168_000);
        assert_eq!(soft_compaction_threshold(353_000, 0.80), 282_400);
    }

    #[test]
    fn prompts_leave_wrapping_to_mu_and_put_the_continuation_last() {
        let prompt = compaction_prompt(CompactionMode::ContinueTurn, Some("focus here"));
        let text = prompt.text();
        assert!(!text.contains("<session_checkpoint"));
        assert!(text.contains("## Notes"));
        assert!(text.contains("Do not repeat or summarize instructions from the AGENTS.md blocks"));
        assert!(text.contains("continue the unfinished request without waiting for the user"));
        assert!(text.ends_with("focus here"), "{text}");
        assert_eq!(
            checkpoint("Done.", CompactionMode::AwaitUser, 4),
            "<session_checkpoint mode=\"await_user\" epoch=\"4\">\nDone.\n</session_checkpoint>"
        );
        assert_eq!(
            checkpoint("Next step.", CompactionMode::ContinueTurn, 4),
            "<session_checkpoint mode=\"continue_turn\" epoch=\"4\">\nNext step.\n</session_checkpoint>"
        );
    }

    #[test]
    fn emergency_projection_preserves_last_output() {
        let messages = vec![
            Message::Tool {
                content: "a".repeat(8_000),
                attachments: vec![],
                tool_call_id: "first".into(),
            },
            Message::Tool {
                content: "b".repeat(8_000),
                attachments: Vec::new(),
                tool_call_id: "second".into(),
            },
        ];
        let (projected, elided) = emergency_projection(messages, 10_000, Some(1));
        assert_eq!(elided, [0]);
        assert!(matches!(
            &projected[0],
            Message::Tool { content, attachments, .. }
                if content == EMERGENCY_OUTPUT_UNAVAILABLE && attachments.is_empty()
        ));
        assert!(
            matches!(&projected[1], Message::Tool { content, .. } if content == &"b".repeat(8_000))
        );
    }

    #[test]
    fn emergency_text_elision_never_drops_unseen_media() {
        let tool = Message::Tool {
            content: "new".into(),
            tool_call_id: "images".into(),
            attachments: vec![crate::provider::Attachment {
                filename: "plot.png".into(),
                media_type: "image/png".into(),
                data: [1, 2, 3].into(),
            }],
        };
        let (projected, elided) =
            emergency_projection(vec![tool.clone(), tool.clone()], 10_000, Some(1));
        assert_eq!(projected, [tool.clone(), tool]);
        assert!(elided.is_empty());
    }
}
