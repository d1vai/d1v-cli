//! `question`: shows the user a question and ends the turn. The answer arrives as the
//! user's next message; the loop treats a `question` result as the end of the turn.

use async_trait::async_trait;
use d1v_core::{Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::args;

const DESCRIPTION: &str = "Ask the user a question when you need their decision or information to continue: to choose between approaches, to clarify an ambiguous request, or to confirm something only they can confirm. The question is shown with the options you give; the user can always type their own answer instead. If you recommend a specific option, make it the first option and add \"(Recommended)\" at the end of its label. Calling this tool ends your turn: the user's answer arrives as their next message. Do not ask for permission to run a tool; tools ask for approval themselves.";

pub struct QuestionTool;

#[derive(Deserialize)]
struct QuestionArgs {
    question: String,
    #[serde(default)]
    options: Vec<OptionArg>,
    #[serde(default, deserialize_with = "args::opt_bool")]
    multiple: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OptionArg {
    Text(String),
    Full {
        label: String,
        #[serde(default)]
        description: Option<String>,
    },
}

#[derive(Serialize)]
struct Choice {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[async_trait]
impl Tool for QuestionTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "question".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "Complete question"},
                    "options": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {"type": "string", "description": "Display text (1-5 words, concise)"},
                                "description": {"type": "string", "description": "Explanation of choice"}
                            },
                            "required": ["label"],
                            "additionalProperties": false
                        }
                    },
                    "multiple": {"type": "boolean", "description": "Allow selecting multiple choices"}
                },
                "required": ["question"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, _ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: QuestionArgs = match args::parse("question", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        let question = args.question.trim().to_string();
        if question.is_empty() {
            return ToolOutput::error("question must be a non-empty string");
        }
        let options: Vec<Choice> = args
            .options
            .into_iter()
            .map(|option| match option {
                OptionArg::Text(label) => Choice {
                    label,
                    description: None,
                },
                OptionArg::Full { label, description } => Choice { label, description },
            })
            .filter(|choice| !choice.label.trim().is_empty())
            .collect();
        ToolOutput::ok(
            "The question is shown to the user. End your turn now without further tool calls; the user's answer will arrive as their next message.",
        )
        .with_detail(json!({
            "question": question,
            "options": options,
            "multiple": args.multiple.unwrap_or(false),
        }))
    }
}
