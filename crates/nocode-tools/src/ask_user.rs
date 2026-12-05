//! AskUserQuestion。对应原 `handlers/ask-user-question.ts` 与 `contracts/tools/ask-user-question.ts`。
//!
//! 原版的答案由权限组件收集后写进入参；这里由工具直接经 [`crate::UserInteraction`] 询问。

use std::collections::HashSet;

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};

use crate::budget::ResultBudget;
use crate::context::{ToolContext, ToolOutcome};
use crate::interaction::{Question, QuestionAnswers};
use crate::traits::{PermissionKind, Tool, UnknownKeys};

const MAX_ASK_USER_QUESTION_MODEL_BYTES: usize = 100_000;
const ASK_USER_QUESTION_TOOL_CHIP_WIDTH: usize = 12;
const NO_ANSWER_MESSAGE: &str = "The user did not provide answers to these questions. Continue using your best judgment; do not treat this as a rejection or invent a user preference.";

const ASK_USER_QUESTION_DESCRIPTION: &str = concat!(
    "Use this tool only when you are blocked on a decision that is genuinely the user's to make: one you cannot resolve from the request, the code, or sensible defaults.\n",
    "\n",
    "Usage notes:\n",
    "- Users will always be able to select \"Other\" to provide custom text input\n",
    "- Use multiSelect: true to allow multiple answers to be selected for a question\n",
    "- If you recommend a specific option, make that the first option in the list and add \"(Recommended)\" at the end of the label\n",
    "\n",
    "Plan mode note: To switch into plan mode, use EnterPlanMode (not this tool). Once in plan mode, use this tool to clarify requirements or choose between approaches BEFORE finalizing your plan. Do NOT use this tool to ask \"Is my plan ready?\", \"Should I proceed?\", or otherwise reference \"the plan\" in questions \u{2014} the user cannot see the plan until you call ExitPlanMode for approval.\n",
    "\n",
    "Reserve this for decisions where the user's answer changes what you do next \u{2014} not for choices with a conventional default or facts you can verify in the codebase yourself. In those cases pick the obvious option, mention it in your response, and proceed.\n",
    "\n",
    "Preview feature:\n",
    "Use the optional `preview` field on options when presenting concrete artifacts that users need to visually compare:\n",
    "- ASCII mockups of UI layouts or components\n",
    "- Code snippets showing different implementations\n",
    "- Diagram variations\n",
    "- Configuration examples\n",
    "\n",
    "Preview content is rendered as markdown in a monospace box. Multi-line text with newlines is supported. When any option has a preview, the UI switches to a side-by-side layout with a vertical option list on the left and preview on the right. Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).\n",
);

pub struct AskUserQuestionTool;

#[async_trait]
impl Tool for AskUserQuestionTool {
    fn name(&self) -> &str {
        "AskUserQuestion"
    }

    fn description(&self) -> &str {
        ASK_USER_QUESTION_DESCRIPTION
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "description": "Questions to ask the user (1-4 questions)",
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": {
                                "type": "string",
                                "description": "The complete question to ask the user. Should be clear, specific, and end with a question mark. Example: \"Which library should we use for date formatting?\" If multiSelect is true, phrase it accordingly, e.g. \"Which features do you want to enable?\""
                            },
                            "header": {
                                "type": "string",
                                "description": "Very short label displayed as a chip/tag (max 12 chars). Examples: \"Auth method\", \"Library\", \"Approach\"."
                            },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "description": "The available choices for this question. Must have 2-4 options. Each option should be a distinct, mutually exclusive choice (unless multiSelect is enabled). There should be no 'Other' option, that will be provided automatically.",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": {
                                            "type": "string",
                                            "description": "The display text for this option that the user will see and select. Should be concise (1-5 words) and clearly describe the choice."
                                        },
                                        "description": {
                                            "type": "string",
                                            "description": "Explanation of what this option means or what will happen if chosen. Useful for providing context about trade-offs or implications."
                                        },
                                        "preview": {
                                            "type": "string",
                                            "description": "Optional preview content rendered when this option is focused. Use for mockups, code snippets, or visual comparisons that help users compare options. See the tool description for the expected content format."
                                        }
                                    },
                                    "required": ["label", "description"],
                                    "additionalProperties": false
                                }
                            },
                            "multiSelect": {
                                "type": "boolean",
                                "default": false,
                                "description": "Set to true to allow the user to select multiple options instead of just one. Use when choices are not mutually exclusive."
                            }
                        },
                        "required": ["question", "header", "options", "multiSelect"],
                        "additionalProperties": false
                    }
                },
                "metadata": {
                    "type": "object",
                    "properties": {
                        "source": {
                            "type": "string",
                            "description": "Optional identifier for the source of this question (e.g., \"remember\" for /remember command). Used for analytics tracking."
                        }
                    },
                    "additionalProperties": false,
                    "description": "Optional metadata for tracking and analytics purposes. Not displayed to user."
                }
            },
            "required": ["questions"],
            "additionalProperties": false
        })
    }

    /// 原版是 `.strict()`：多余的参数报给模型。
    fn unknown_keys(&self) -> UnknownKeys {
        UnknownKeys::Reject
    }

    /// 免走权限闸门：问用户本身就是确认，且 yolo 模式也要问。
    fn permission(&self) -> PermissionKind {
        PermissionKind::ReadOnly
    }

    fn result_budget(&self) -> ResultBudget {
        ResultBudget::truncate(
            MAX_ASK_USER_QUESTION_MODEL_BYTES,
            MAX_ASK_USER_QUESTION_MODEL_BYTES,
        )
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> ToolOutcome {
        let questions = match parse_questions(input) {
            Ok(questions) => questions,
            Err(message) => {
                return ToolOutcome::failure(format!(
                    "InputValidationError: AskUserQuestion: {message}"
                ))
            }
        };
        let Some(interaction) = &ctx.interaction else {
            return ToolOutcome::err(
                "AskUserQuestion is not available: no interactive front end is attached",
            );
        };
        let answered = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                return ToolOutcome::err("AskUserQuestion was cancelled before answers were returned")
            }
            answered = interaction.ask_questions(&questions) => answered,
        };
        match answered {
            Ok(answers) => match validate_answers(&answers) {
                Ok(()) => ToolOutcome::ok(format_model_content(&questions, &answers)),
                Err(message) => ToolOutcome::err(message),
            },
            Err(message) => ToolOutcome::err(message),
        }
    }
}

fn parse_questions(input: &Value) -> Result<Vec<Question>, String> {
    let raw = input.get("questions").ok_or("questions is required")?;
    let questions: Vec<Question> =
        serde_json::from_value(raw.clone()).map_err(|e| e.to_string())?;
    if questions.is_empty() || questions.len() > 4 {
        return Err("questions must contain 1-4 items".to_string());
    }
    let texts: HashSet<&str> = questions.iter().map(|q| q.question.as_str()).collect();
    if texts.len() != questions.len() {
        return Err("Question texts must be unique".to_string());
    }
    for question in &questions {
        if question.header.chars().count() > ASK_USER_QUESTION_TOOL_CHIP_WIDTH {
            return Err(format!(
                "header \"{}\" exceeds {ASK_USER_QUESTION_TOOL_CHIP_WIDTH} characters",
                question.header
            ));
        }
        if question.options.len() < 2 || question.options.len() > 4 {
            return Err(format!(
                "question \"{}\" must have 2-4 options",
                question.question
            ));
        }
        let labels: HashSet<&str> = question.options.iter().map(|o| o.label.as_str()).collect();
        if labels.len() != question.options.len() {
            return Err("Option labels must be unique within each question".to_string());
        }
        if question
            .options
            .iter()
            .any(|o| o.label.trim().eq_ignore_ascii_case("other"))
        {
            return Err(
                "Do not include an Other option; clients provide it automatically".to_string(),
            );
        }
        for option in &question.options {
            if let Some(preview) = &option.preview {
                validate_preview(preview)?;
            }
        }
    }
    Ok(questions)
}

fn insensitive(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .expect("静态正则")
}

/// 预览若含 HTML，只接受片段，不接受整页和脚本。
fn validate_preview(preview: &str) -> Result<(), String> {
    const TAG: &str = r"</?\s*[a-z][a-z0-9:-]*(?:\s[^<>]*)?>";
    if !insensitive(&format!("<!doctype\\b|<!--|{TAG}")).is_match(preview) {
        return Ok(());
    }
    if insensitive(r"<!doctype\b|</?\s*(?:html|body)\b").is_match(preview) {
        return Err("HTML preview must be a fragment without html, body, or doctype".to_string());
    }
    if insensitive(r"</?\s*(?:script|style)\b").is_match(preview) {
        return Err("HTML preview cannot contain script or style tags".to_string());
    }
    if !insensitive(TAG).is_match(preview) {
        return Err("HTML preview must contain an HTML tag".to_string());
    }
    Ok(())
}

fn validate_answers(answers: &QuestionAnswers) -> Result<(), String> {
    match answers
        .answers
        .iter()
        .find(|(_, answer)| answer.trim().is_empty())
    {
        Some((question, _)) => Err(format!(
            "Blank answer is not allowed for question: {question}"
        )),
        None => Ok(()),
    }
}

fn format_model_content(questions: &[Question], answers: &QuestionAnswers) -> String {
    if answers.answers.is_empty() {
        return NO_ANSWER_MESSAGE.to_string();
    }
    // 按提问顺序列出答案，答案表里多出来的键排在后面
    let ordered = questions
        .iter()
        .filter_map(|q| answers.answers.get_key_value(&q.question))
        .chain(
            answers
                .answers
                .iter()
                .filter(|(key, _)| !questions.iter().any(|q| q.question == **key)),
        );
    let answers_text = ordered
        .map(|(question, answer)| {
            let mut parts = vec![format!("\"{question}\"=\"{answer}\"")];
            if let Some(annotation) = answers.annotations.get(question) {
                if let Some(preview) = annotation.preview.as_deref().filter(|p| !p.is_empty()) {
                    parts.push(format!("selected preview:\n{preview}"));
                }
                if let Some(notes) = annotation.notes.as_deref().filter(|n| !n.is_empty()) {
                    parts.push(format!("user notes: {notes}"));
                }
            }
            parts.join(" ")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let unanswered = questions
        .iter()
        .filter(|q| !answers.answers.contains_key(&q.question))
        .count();
    if unanswered > 0 {
        return format!(
            "The user answered some questions and skipped {unanswered}. Provided answers: {answers_text}. Continue with the provided answers and use your best judgment for the unanswered questions; do not invent user preferences."
        );
    }
    format!("User has answered your questions: {answers_text}. You can now continue with the user's answers in mind.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::{
        PlanDecision, PlanModeTransition, QuestionAnnotation, UserInteraction,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Scripted {
        answers: QuestionAnswers,
        asked: Mutex<Vec<Question>>,
    }

    #[async_trait]
    impl UserInteraction for Scripted {
        async fn ask_questions(&self, questions: &[Question]) -> Result<QuestionAnswers, String> {
            self.asked.lock().unwrap().extend_from_slice(questions);
            Ok(self.answers.clone())
        }
        async fn review_plan(&self, _plan: &str) -> Result<PlanDecision, String> {
            Ok(PlanDecision::Approved)
        }
        fn is_plan_mode(&self) -> bool {
            false
        }
        async fn enter_plan_mode(&self) -> Result<PlanModeTransition, String> {
            Err("unused".into())
        }
        async fn exit_plan_mode(&self) -> Result<PlanModeTransition, String> {
            Err("unused".into())
        }
    }

    fn input() -> Value {
        json!({"questions": [{
            "question": "Which library?",
            "header": "Library",
            "options": [
                {"label": "date-fns", "description": "small"},
                {"label": "dayjs", "description": "smaller"}
            ],
            "multiSelect": false
        }]})
    }

    fn ctx_with(answers: QuestionAnswers) -> (ToolContext, Arc<Scripted>) {
        let scripted = Arc::new(Scripted {
            answers,
            ..Default::default()
        });
        let ctx = ToolContext::new(std::env::temp_dir()).with_interaction(scripted.clone());
        (ctx, scripted)
    }

    fn answered(question: &str, answer: &str) -> QuestionAnswers {
        let mut answers = QuestionAnswers::default();
        answers
            .answers
            .insert(question.to_string(), answer.to_string());
        answers
    }

    #[tokio::test]
    async fn without_a_front_end_the_tool_says_so() {
        let ctx = ToolContext::new(std::env::temp_dir());
        let out = AskUserQuestionTool.execute(&input(), &ctx).await;
        assert!(!out.ok);
        assert_eq!(
            out.output,
            "AskUserQuestion is not available: no interactive front end is attached"
        );
    }

    #[tokio::test]
    async fn an_answer_reaches_the_model() {
        let (ctx, scripted) = ctx_with(answered("Which library?", "dayjs"));
        let out = AskUserQuestionTool.execute(&input(), &ctx).await;
        assert_eq!(
            out.output,
            "User has answered your questions: \"Which library?\"=\"dayjs\". You can now continue with the user's answers in mind."
        );
        assert_eq!(scripted.asked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn no_answer_is_not_a_rejection() {
        let (ctx, _) = ctx_with(QuestionAnswers::default());
        let out = AskUserQuestionTool.execute(&input(), &ctx).await;
        assert!(out.ok);
        assert_eq!(out.output, NO_ANSWER_MESSAGE);
    }

    #[tokio::test]
    async fn annotations_are_included() {
        let mut answers = answered("Which library?", "dayjs");
        answers.annotations.insert(
            "Which library?".to_string(),
            QuestionAnnotation {
                preview: Some("code".into()),
                notes: Some("keep it small".into()),
            },
        );
        let (ctx, _) = ctx_with(answers);
        let out = AskUserQuestionTool.execute(&input(), &ctx).await;
        assert!(
            out.output.contains(
                "\"Which library?\"=\"dayjs\" selected preview:\ncode user notes: keep it small"
            ),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn partial_answers_say_how_many_were_skipped() {
        let mut value = input();
        let mut second = value["questions"][0].clone();
        second["question"] = json!("Which test runner?");
        value["questions"].as_array_mut().unwrap().push(second);
        let (ctx, _) = ctx_with(answered("Which library?", "dayjs"));
        let out = AskUserQuestionTool.execute(&value, &ctx).await;
        assert!(
            out.output
                .starts_with("The user answered some questions and skipped 1."),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn blank_answers_are_an_error() {
        let (ctx, _) = ctx_with(answered("Which library?", "  "));
        let out = AskUserQuestionTool.execute(&input(), &ctx).await;
        assert!(!out.ok);
        assert_eq!(
            out.output,
            "Blank answer is not allowed for question: Which library?"
        );
    }

    #[tokio::test]
    async fn cancellation_stops_the_wait() {
        struct Never;
        #[async_trait]
        impl UserInteraction for Never {
            async fn ask_questions(&self, _: &[Question]) -> Result<QuestionAnswers, String> {
                std::future::pending().await
            }
            async fn review_plan(&self, _: &str) -> Result<PlanDecision, String> {
                std::future::pending().await
            }
            fn is_plan_mode(&self) -> bool {
                false
            }
            async fn enter_plan_mode(&self) -> Result<PlanModeTransition, String> {
                Err("unused".into())
            }
            async fn exit_plan_mode(&self) -> Result<PlanModeTransition, String> {
                Err("unused".into())
            }
        }
        let ctx = ToolContext::new(std::env::temp_dir()).with_interaction(Arc::new(Never));
        ctx.cancel.cancel();
        let out = AskUserQuestionTool.execute(&input(), &ctx).await;
        assert_eq!(
            out.output,
            "AskUserQuestion was cancelled before answers were returned"
        );
    }

    #[test]
    fn validation_mirrors_the_contract() {
        let check = |mutate: &dyn Fn(&mut Value)| {
            let mut value = input();
            mutate(&mut value);
            parse_questions(&value)
        };
        assert!(check(&|_| {}).is_ok());
        assert!(check(&|v| v["questions"] = json!([])).is_err());
        assert!(check(&|v| v["questions"][0]["header"] = json!("much too long header")).is_err());
        assert_eq!(
            check(&|v| v["questions"][0]["options"][1]["label"] = json!("date-fns")).unwrap_err(),
            "Option labels must be unique within each question"
        );
        assert_eq!(
            check(&|v| v["questions"][0]["options"][1]["label"] = json!(" other ")).unwrap_err(),
            "Do not include an Other option; clients provide it automatically"
        );
        assert!(check(&|v| {
            v["questions"][0]["options"]
                .as_array_mut()
                .unwrap()
                .truncate(1);
        })
        .is_err());
        // 同一批问题的文本必须不同
        assert_eq!(
            check(&|v| {
                let dup = v["questions"][0].clone();
                v["questions"].as_array_mut().unwrap().push(dup);
            })
            .unwrap_err(),
            "Question texts must be unique"
        );
    }

    #[test]
    fn previews_may_be_html_fragments_only() {
        assert!(validate_preview("plain text with 1 < 2").is_ok());
        assert!(validate_preview("<div>ok</div>").is_ok());
        assert!(validate_preview("<html><body>x</body></html>").is_err());
        assert!(validate_preview("<div><script>x</script></div>").is_err());
        assert_eq!(
            validate_preview("<!-- only a comment -->").unwrap_err(),
            "HTML preview must contain an HTML tag"
        );
    }
}
