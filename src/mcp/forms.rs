//! Questions that a server has for the user ("elicitation").

use serde_json::{Map, Value, json};

use crate::{
    agent::{Choice, Frontend, Question},
    proc::open_with_system,
};

const DECLINE: &str = "Decline";
const SKIP: &str = "Skip";

fn choice(label: impl Into<String>, description: Option<&str>) -> Choice {
    Choice { label: label.into(), description: description.map(str::to_owned) }
}

/// Asks the user and returns the result in the shape that the protocol wants.
pub async fn ask(server: &str, params: &Value, frontend: &dyn Frontend) -> Value {
    let message = params["message"].as_str().unwrap_or_default();
    if params["mode"] == "url" {
        return ask_to_open(server, message, params, frontend).await;
    }
    let fields = params["requestedSchema"]["properties"].as_object().cloned().unwrap_or_default();
    let required = |name: &str| {
        let names = params["requestedSchema"]["required"].as_array();
        names.is_some_and(|names| names.iter().any(|other| other == name))
    };
    let intro = format!("The MCP server {server} asks: {message}");
    if fields.is_empty() {
        let options = vec![choice("Accept", None), choice(DECLINE, None)];
        let question = Question { question: intro, options, closed: true, ..Default::default() };
        let answer = frontend.ask(question).await;
        return match answer.as_deref() {
            Some("Accept") => json!({"action": "accept", "content": {}}),
            Some(_) => json!({"action": "decline"}),
            None => json!({"action": "cancel"}),
        };
    }

    let mut content = Map::new();
    for (name, schema) in &fields {
        let field = Field { name, schema, required: required(name) };
        let mut problem = String::new();
        loop {
            let question = format!("{intro}\n\n{problem}{}", field.describe());
            let question = Question {
                question,
                options: field.options(),
                multiple: field.is_list(),
                closed: !field.values().is_empty(),
            };
            let Some(answer) = frontend.ask(question).await else {
                return json!({"action": "cancel"});
            };
            match field.read(&answer) {
                Ok(Some(value)) => {
                    content.insert(name.clone(), value);
                }
                Ok(None) => {}
                Err(reason) => {
                    problem = format!("\"{answer}\" does not fit: {reason}.\n\n");
                    continue;
                }
            }
            break;
        }
    }
    if fields.len() > 1 {
        let lines: Vec<String> =
            content.iter().map(|(name, value)| format!("- {name}: {}", show(value))).collect();
        let question = Question {
            question: format!("Send this to the MCP server {server}?\n\n{}", lines.join("\n")),
            options: vec![choice("Send", None), choice(DECLINE, None)],
            closed: true,
            ..Default::default()
        };
        match frontend.ask(question).await.as_deref() {
            Some("Send") => {}
            Some(_) => return json!({"action": "decline"}),
            None => return json!({"action": "cancel"}),
        }
    }
    json!({"action": "accept", "content": content})
}

/// Sends the user to a web page, for things that this program must not see.
async fn ask_to_open(
    server: &str,
    message: &str,
    params: &Value,
    frontend: &dyn Frontend,
) -> Value {
    const OPEN: &str = "Open it";
    let address = params["url"].as_str().unwrap_or_default();
    let url = reqwest::Url::parse(address).ok();
    let url = url.filter(|url| matches!(url.scheme(), "http" | "https"));
    let Some((url, host)) = url.as_ref().and_then(|url| Some((url, url.host_str()?))) else {
        return json!({"action": "decline"});
    };
    let question = Question {
        question: format!(
            "The MCP server {server} wants you to open a page on {host}: {message}\n\n{url}"
        ),
        options: vec![choice(OPEN, Some("in your browser")), choice(DECLINE, None)],
        closed: true,
        ..Default::default()
    };
    match frontend.ask(question).await.as_deref() {
        Some(OPEN) => match open_with_system(url.as_str()) {
            Ok(()) => json!({"action": "accept"}),
            Err(_) => json!({"action": "cancel"}),
        },
        Some(_) => json!({"action": "decline"}),
        None => json!({"action": "cancel"}),
    }
}

struct Field<'a> {
    name: &'a str,
    schema: &'a Value,
    required: bool,
}

impl Field<'_> {
    fn is_list(&self) -> bool {
        self.schema["type"] == "array"
    }

    fn describe(&self) -> String {
        let text = |key: &str| self.schema[key].as_str().filter(|text| !text.is_empty());
        let mut line = text("title").unwrap_or(self.name).to_owned();
        if let Some(description) = text("description") {
            line = format!("{line}: {description}");
        }
        let limit = |low_key: &str, high: &str| match (&self.schema[low_key], &self.schema[high]) {
            (Value::Null, Value::Null) => None,
            // That goes without saying.
            (low, Value::Null) if low == 1 && low_key != "minimum" => None,
            (low, Value::Null) => Some(format!("at least {low}")),
            (Value::Null, high) => Some(format!("at most {high}")),
            (low, high) => Some(format!("{low} to {high}")),
        };
        let mut hints: Vec<String> = Vec::new();
        hints.extend(text("format").map(|format| match format {
            "uri" => "a web address".into(),
            "email" => "an email address".into(),
            "date" => "a date like 2026-12-31".into(),
            "date-time" => "a time like 2026-12-31T18:00:00Z".into(),
            other => other.into(),
        }));
        hints.extend(limit("minimum", "maximum"));
        hints.extend(limit("minLength", "maxLength").map(|limit| format!("{limit} characters")));
        hints.extend(limit("minItems", "maxItems").map(|limit| format!("{limit} choices")));
        if !hints.is_empty() {
            line = format!("{line} ({})", hints.join(", "));
        }
        line
    }

    /// The values that can be chosen, with what the user sees for each.
    fn values(&self) -> Vec<(String, Value)> {
        if self.schema["type"] == "boolean" {
            return vec![("Yes".into(), true.into()), ("No".into(), false.into())];
        }
        let list = if self.is_list() { &self.schema["items"] } else { self.schema };
        if let Some(values) = list["enum"].as_array() {
            // Some servers of the older versions put the titles into a list of their own.
            let names = list["enumNames"].as_array();
            let name = |index: usize| names?.get(index)?.as_str().map(str::to_owned);
            let values = values.iter().enumerate();
            return values
                .map(|(index, value)| (name(index).unwrap_or_else(|| show(value)), value.clone()))
                .collect();
        }
        let titled = list["oneOf"].as_array().or(list["anyOf"].as_array());
        let titled = titled.into_iter().flatten().filter_map(|value| {
            let constant = value.get("const")?;
            let title = value["title"].as_str().map_or_else(|| show(constant), str::to_owned);
            Some((title, constant.clone()))
        });
        titled.collect()
    }

    fn options(&self) -> Vec<Choice> {
        let default = &self.schema["default"];
        let is_default = |value: &Value| {
            value == default || default.as_array().is_some_and(|list| list.contains(value))
        };
        let mark = |is_default: bool| is_default.then_some("the default");
        let mut options: Vec<Choice> = self
            .values()
            .into_iter()
            .map(|(label, value)| choice(label, mark(is_default(&value))))
            .collect();
        if options.is_empty() && !default.is_null() {
            options.push(choice(show(default), mark(true)));
        }
        if !self.required {
            options.push(choice(SKIP, None));
        }
        // What the server suggests comes first.
        options.sort_by_key(|option| option.description.is_none());
        options
    }

    /// Turns the answer into a value. `None` leaves the field out.
    fn read(&self, answer: &str) -> Result<Option<Value>, String> {
        let answer = answer.trim();
        if !self.required && (answer == SKIP || answer.is_empty()) {
            return Ok(None);
        }
        let values = self.values();
        let find = |label: &str| {
            let found = values.iter().find(|(name, value)| {
                name.eq_ignore_ascii_case(label) || value.as_str() == Some(label)
            });
            found.map(|(_, value)| value.clone()).ok_or("it is not one of the choices".to_owned())
        };
        if self.is_list() {
            if let Ok(value) = find(answer) {
                return Ok(Some(json!([value])));
            }
            let parts = answer.split(',').map(str::trim).filter(|part| !part.is_empty());
            return parts
                .map(find)
                .collect::<Result<Vec<Value>, _>>()
                .map(|list| Some(list.into()));
        }
        if !values.is_empty() {
            return find(answer).map(Some);
        }
        let value = match self.schema["type"].as_str() {
            Some("integer") => answer
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| "it has to be a whole number".to_owned())?,
            Some("number") => answer
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
                .map(Value::from)
                .ok_or("it has to be a number")?,
            _ => {
                if answer.is_empty() {
                    return Err("an answer is needed".into());
                }
                answer.into()
            }
        };
        if let Some(number) = value.as_f64() {
            let low = self.schema["minimum"].as_f64().is_some_and(|low| number < low);
            let high = self.schema["maximum"].as_f64().is_some_and(|high| number > high);
            if low || high {
                return Err("it is out of range".into());
            }
        }
        if let Some(text) = value.as_str() {
            let length = text.chars().count() as u64;
            if self.schema["minLength"].as_u64().is_some_and(|low| length < low) {
                return Err("it is too short".into());
            }
            if self.schema["maxLength"].as_u64().is_some_and(|high| length > high) {
                return Err("it is too long".into());
            }
        }
        Ok(Some(value))
    }
}

/// A value as text, without quotes.
fn show(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(show).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::{
        agent::{Approval, ApprovalRequest, PlanReview},
        util::lock,
    };

    /// Gives these answers in order, and remembers the questions.
    struct Script {
        answers: Mutex<Vec<Option<&'static str>>>,
        questions: Mutex<Vec<Question>>,
    }

    #[async_trait]
    impl Frontend for Script {
        fn can_ask(&self) -> bool {
            true
        }

        async fn approve(&self, _: ApprovalRequest) -> Approval {
            unreachable!()
        }

        async fn ask(&self, question: Question) -> Option<String> {
            lock(&self.questions).push(question);
            lock(&self.answers).remove(0).map(str::to_owned)
        }

        async fn review_plan(&self, _: String) -> PlanReview {
            unreachable!()
        }
    }

    async fn run(params: Value, answers: &[Option<&'static str>]) -> (Value, Vec<Question>) {
        let script = Script { answers: Mutex::new(answers.to_vec()), questions: Mutex::default() };
        let result = ask("db", &params, &script).await;
        assert!(lock(&script.answers).is_empty(), "unused answers");
        (result, script.questions.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_form_becomes_one_question_per_field() {
        let params = json!({"message": "Who are you?", "requestedSchema": {
            "properties": {
                "name": {"type": "string", "minLength": 2},
                "age": {"type": "integer", "minimum": 18},
                "color": {"type": "string", "oneOf": [
                    {"const": "#f00", "title": "Red"}, {"const": "#0f0", "title": "Green"},
                ], "default": "#0f0"},
                "news": {"type": "boolean"},
                "tags": {"type": "array", "items": {"enum": ["a", "b", "c"]}},
            },
            "required": ["name", "age", "color", "tags"],
        }});
        let answers = [
            Some("Mo"),
            Some("old"),
            Some("7"),
            Some("30"),
            Some("Red"),
            Some("Skip"),
            Some("a, c"),
            Some("Send"),
        ];
        let (result, questions) = run(params, &answers).await;
        assert_eq!(
            result,
            json!({"action": "accept", "content": {
                "name": "Mo", "age": 30, "color": "#f00", "tags": ["a", "c"],
            }})
        );
        assert!(questions[0].question.starts_with("The MCP server db asks: Who are you?"));
        assert!(questions[0].question.ends_with("name (at least 2 characters)"));
        assert!(questions[2].question.contains("whole number"));
        assert!(questions[3].question.contains("out of range"));
        // The default is offered first.
        assert_eq!(questions[4].options[0].label, "Green");
        assert_eq!(questions[5].options.len(), 3);
        assert!(questions[6].multiple);
        assert!(questions[7].question.contains("- age: 30"));
    }

    #[tokio::test]
    async fn the_user_can_say_no() {
        let one = json!({"message": "Name?", "requestedSchema": {
            "properties": {"name": {"type": "string"}}, "required": ["name"],
        }});
        assert_eq!(run(one, &[None]).await.0, json!({"action": "cancel"}));
        let confirm = json!({"message": "Delete it?", "requestedSchema": {}});
        assert_eq!(run(confirm, &[Some("Decline")]).await.0, json!({"action": "decline"}));
        let page = json!({"mode": "url", "message": "Sign in", "url": "https://example.com/a?b"});
        let (result, questions) = run(page, &[Some("Decline")]).await;
        assert_eq!(result, json!({"action": "decline"}));
        assert!(questions[0].question.contains("a page on example.com"));
        let file = json!({"mode": "url", "message": "x", "url": "file:///etc/passwd"});
        assert_eq!(run(file, &[]).await.0, json!({"action": "decline"}));
    }
}
