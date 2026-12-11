use super::*;
use crate::protocol::{
    Content,
    counting::{self, CountProtocol},
};
use minijinja::{Environment, UndefinedBehavior};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::Path,
};

pub(super) struct Artifacts {
    pub hash: [u8; 32],
    tokenizer: Vec<u8>,
    metadata: Value,
    chat: String,
    tools: Option<String>,
}
fn config_error(message: &str) -> Error {
    Error::Config(message.into())
}
fn read(path: &Path, limit: usize, total: &mut usize, total_limit: usize) -> Result<Vec<u8>> {
    if !std::fs::metadata(path)
        .map_err(|_| config_error("cannot stat configured tokenizer artifact"))?
        .is_file()
    {
        return Err(config_error("tokenizer artifact must be a regular file"));
    }
    let file = std::fs::File::open(path)
        .map_err(|_| config_error("cannot open configured tokenizer artifact"))?;
    if !file.metadata()?.is_file() {
        return Err(config_error("tokenizer artifact must be a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    *total = total
        .checked_add(bytes.len())
        .ok_or_else(|| config_error("tokenizer size overflow"))?;
    if bytes.len() > limit || *total > total_limit {
        return Err(config_error("tokenizer artifact byte limit exceeded"));
    }
    Ok(bytes)
}
fn templates(value: Option<&Value>) -> Result<(String, Option<String>)> {
    match value {
        Some(Value::String(s)) => Ok((s.clone(), None)),
        Some(Value::Array(entries)) => {
            let mut map = BTreeMap::new();
            for entry in entries {
                let name = entry["name"]
                    .as_str()
                    .ok_or_else(|| config_error("invalid named chat template"))?;
                let text = entry["template"]
                    .as_str()
                    .ok_or_else(|| config_error("invalid named chat template"))?;
                if map.insert(name, text).is_some() {
                    return Err(config_error("duplicate named chat template"));
                }
            }
            let chat = map
                .get("default")
                .copied()
                .or_else(|| {
                    if map.len() == 1 {
                        map.values().next().copied()
                    } else {
                        None
                    }
                })
                .ok_or_else(|| config_error("chat template has no unambiguous default"))?;
            Ok((chat.into(), map.get("tool_use").map(|s| (*s).into())))
        }
        Some(Value::Object(map)) => {
            let chat = map
                .get("default")
                .and_then(Value::as_str)
                .ok_or_else(|| config_error("chat template has no default"))?;
            Ok((
                chat.into(),
                map.get("tool_use")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ))
        }
        _ => Err(config_error(
            "local chat token counting requires a chat_template or tokenizer_config.json chat template",
        )),
    }
}
impl Artifacts {
    pub(super) fn read(
        spec: &TokenizerConfig,
        limits: &TokenCountingConfig,
        total: &mut usize,
    ) -> Result<Self> {
        let tokenizer = read(
            &spec.path,
            limits.max_file_bytes,
            total,
            limits.max_total_file_bytes,
        )?;
        let automatic = spec.path.with_file_name("tokenizer_config.json");
        let metadata_path = spec
            .tokenizer_config
            .as_ref()
            .or_else(|| automatic.is_file().then_some(&automatic));
        let metadata: Value = if let Some(path) = metadata_path {
            serde_json::from_slice(&read(
                path,
                1024 * 1024,
                total,
                limits.max_total_file_bytes,
            )?)
            .map_err(|_| config_error("invalid tokenizer_config.json"))?
        } else {
            json!({})
        };
        if !metadata.is_object() {
            return Err(config_error("tokenizer_config must be an object"));
        }
        let automatic_template = spec.path.with_file_name("chat_template.jinja");
        let template_path = spec.chat_template.as_ref().or_else(|| {
            (metadata.get("chat_template").is_none() && automatic_template.is_file())
                .then_some(&automatic_template)
        });
        let (chat, tools) = if let Some(path) = template_path {
            let bytes = read(path, 1024 * 1024, total, limits.max_total_file_bytes)?;
            (
                String::from_utf8(bytes).map_err(|_| config_error("chat template is not UTF-8"))?,
                None,
            )
        } else {
            templates(metadata.get("chat_template"))?
        };
        if chat.is_empty() {
            return Err(config_error("chat template must not be empty"));
        }
        let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
        for bytes in [
            &tokenizer[..],
            &serde_json::to_vec(&metadata)?[..],
            chat.as_bytes(),
            tools.as_deref().unwrap_or("").as_bytes(),
            &serde_json::to_vec(&spec.template_kwargs)?[..],
            &[u8::from(spec.add_generation_prompt)],
        ] {
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        let mut hash = [0; 32];
        hash.copy_from_slice(hasher.finish().as_ref());
        Ok(Self {
            hash,
            tokenizer,
            metadata,
            chat,
            tools,
        })
    }
}
pub(crate) struct Loaded {
    pub(super) hash: [u8; 32],
    tokenizer: tokenizers::Tokenizer,
    environment: Environment<'static>,
    tools_template: bool,
    context: serde_json::Map<String, Value>,
    generation_prompt: bool,
}
impl Loaded {
    pub(super) fn load(spec: &TokenizerConfig, artifacts: Artifacts) -> Result<Self> {
        let mut tokenizer = tokenizers::Tokenizer::from_bytes(&artifacts.tokenizer)
            .map_err(|_| config_error("invalid Hugging Face tokenizer.json"))?;
        // Counting must never truncate or pad according to training artifacts.
        tokenizer
            .with_truncation(None)
            .map_err(|_| config_error("invalid tokenizer truncation"))?;
        tokenizer.with_padding(None);
        let mut model = tokenizer.get_model().clone();
        if let tokenizers::models::ModelWrapper::BPE(bpe) = &mut model {
            bpe.dropout = None;
        }
        // Do not retain user prompt fragments in a long-lived shared model cache.
        model.resize_cache(0);
        tokenizer.with_model(model);
        if let Some(added) = artifacts
            .metadata
            .get("added_tokens_decoder")
            .and_then(Value::as_object)
        {
            let mut entries = added
                .iter()
                .map(|(id, value)| {
                    id.parse::<u32>()
                        .map(|id| (id, value))
                        .map_err(|_| config_error("invalid added token ID"))
                })
                .collect::<Result<Vec<_>>>()?;
            entries.sort_by_key(|(id, _)| *id);
            for (id, value) in entries {
                let content = value
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| config_error("invalid added token metadata"))?;
                if let Some(existing) = tokenizer.token_to_id(content) {
                    if existing != id {
                        return Err(config_error("tokenizer.json and added token IDs disagree"));
                    }
                    continue;
                }
                let special = value
                    .get("special")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let token = tokenizers::AddedToken::from(content.to_owned(), special)
                    .single_word(
                        value
                            .get("single_word")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    )
                    .lstrip(
                        value
                            .get("lstrip")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    )
                    .rstrip(
                        value
                            .get("rstrip")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    )
                    .normalized(
                        value
                            .get("normalized")
                            .and_then(Value::as_bool)
                            .unwrap_or(!special),
                    );
                tokenizer.add_tokens(&[token]);
                if tokenizer.token_to_id(content) != Some(id) {
                    return Err(config_error("added token vocabulary has incompatible IDs"));
                }
            }
        }
        for (name, value) in artifacts.metadata.as_object().expect("validated metadata") {
            if name.ends_with("_token") || name == "additional_special_tokens" {
                let tokens: Vec<&Value> = value
                    .as_array()
                    .map(|v| v.iter().collect())
                    .unwrap_or_else(|| vec![value]);
                for value in tokens {
                    if let Some(content) = value
                        .as_str()
                        .or_else(|| value.get("content").and_then(Value::as_str))
                        .filter(|v| !v.is_empty())
                    {
                        let token = tokenizers::AddedToken::from(content.to_owned(), true)
                            .single_word(
                                value
                                    .get("single_word")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            )
                            .lstrip(
                                value
                                    .get("lstrip")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            )
                            .rstrip(
                                value
                                    .get("rstrip")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            )
                            .normalized(
                                value
                                    .get("normalized")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            );
                        tokenizer.add_special_tokens(&[token]);
                    }
                }
            }
        }
        let mut environment = Environment::new();
        environment.set_undefined_behavior(UndefinedBehavior::Strict);
        environment.set_fuel(Some(5_000_000));
        environment.set_recursion_limit(64);
        environment
            .set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        environment.add_filter("tojson", hf_tojson);
        environment.add_function(
            "raise_exception",
            |message: String| -> std::result::Result<String, minijinja::Error> {
                Err(minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    message,
                ))
            },
        );
        environment
            .add_template_owned("chat".to_owned(), artifacts.chat)
            .map_err(|_| config_error("invalid Jinja chat template"))?;
        let tools_template = artifacts.tools.is_some();
        if let Some(tools) = artifacts.tools {
            environment
                .add_template_owned("tools".to_owned(), tools)
                .map_err(|_| config_error("invalid tool chat template"))?;
        }
        let mut context = serde_json::Map::new();
        for (key, value) in artifacts.metadata.as_object().expect("validated metadata") {
            if key == "additional_special_tokens" {
                let tokens: Vec<_> = value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| {
                        v.as_str()
                            .or_else(|| v.get("content").and_then(Value::as_str))
                    })
                    .collect();
                context.insert(key.clone(), json!(tokens));
            } else if key.ends_with("_token") {
                let value = value
                    .as_str()
                    .or_else(|| value.get("content").and_then(Value::as_str))
                    .unwrap_or("");
                context.insert(key.clone(), json!(value));
            }
        }
        for name in ["bos_token", "eos_token", "unk_token", "pad_token"] {
            context.entry(name).or_insert(json!(""));
        }
        context.extend(spec.template_kwargs.clone());
        Ok(Self {
            hash: artifacts.hash,
            tokenizer,
            environment,
            tools_template,
            context,
            generation_prompt: spec.add_generation_prompt,
        })
    }
    pub(crate) fn count(
        &self,
        protocol: CountProtocol,
        body: &Value,
        model: &str,
        limit: usize,
    ) -> Result<u64> {
        let canonical = counting::canonical(protocol, body, model)?;
        if canonical.messages.iter().flat_map(|m| &m.content).any(|c| {
            matches!(
                c,
                Content::Media(_)
                    | Content::Refusal(_)
                    | Content::Reasoning { .. }
                    | Content::RedactedThinking(_)
                    | Content::ReasoningDetails(_)
            )
        }) {
            return Err(Error::Unsupported("local tokenizer supports text and client function tools, not media or hidden provider state".into()));
        }
        let (messages, tools) = if protocol == CountProtocol::Openai {
            // Preserve native role/name fields instead of silently normalizing a
            // developer message into a system message in a model's own template.
            let mut messages = body["messages"]
                .as_array()
                .ok_or_else(|| Error::Invalid("messages must be an array".into()))?
                .clone();
            for message in &mut messages {
                if let Some(parts) = message["content"].as_array() {
                    let text: String = parts
                        .iter()
                        .map(|p| p["text"].as_str().unwrap_or(""))
                        .collect();
                    message["content"] = json!(text);
                }
                if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    for call in calls {
                        if let Some(arguments) = call["function"]["arguments"].as_str() {
                            call["function"]["arguments"] = serde_json::from_str(arguments)
                                .map_err(|_| Error::Invalid("invalid tool arguments".into()))?;
                        }
                    }
                }
            }
            (
                json!(messages),
                body.get("tools").cloned().unwrap_or(Value::Null),
            )
        } else {
            let mut messages = Vec::new();
            for message in &canonical.messages {
                let mut text = String::new();
                let mut calls = Vec::new();
                let before = messages.len();
                let flush = |messages: &mut Vec<Value>,
                             text: &mut String,
                             calls: &mut Vec<Value>| {
                    if !text.is_empty() || !calls.is_empty() {
                        let mut value = json!({"role": if message.role == "tool" { "user" } else { &message.role }, "content": std::mem::take(text)});
                        if !calls.is_empty() {
                            value["tool_calls"] = json!(std::mem::take(calls));
                        }
                        messages.push(value);
                    }
                };
                for content in &message.content {
                    match content {
                        Content::Text(t) => text.push_str(t),
                        Content::ToolCall { id, name, arguments, .. } => calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}})),
                        Content::ToolResult { id, result, .. } => {
                            flush(&mut messages, &mut text, &mut calls);
                            messages.push(json!({"role":"tool","tool_call_id":id,"content":result.as_str().map(str::to_owned).unwrap_or_else(|| result.to_string())}));
                        },
                        _ => unreachable!("validated text/tools"),
                    }
                }
                flush(&mut messages, &mut text, &mut calls);
                if messages.len() == before {
                    messages.push(json!({"role":message.role,"content":""}));
                }
            }
            let tools = if canonical.tools.is_empty() {
                Value::Null
            } else {
                json!(canonical.tools.iter().map(|t| json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}})).collect::<Vec<_>>())
            };
            (json!(messages), tools)
        };
        let template = if self.tools_template && tools.as_array().is_some_and(|t| !t.is_empty()) {
            "tools"
        } else {
            "chat"
        };
        let mut context = self.context.clone();
        context.insert("messages".into(), messages);
        context.insert("tools".into(), tools);
        context.insert(
            "add_generation_prompt".into(),
            json!(self.generation_prompt),
        );
        let mut output = BoundedText {
            bytes: Vec::new(),
            limit,
        };
        self.environment
            .get_template(template)
            .expect("prepared template")
            .render_captured_to(context, &mut output)
            .map_err(|_| {
                Error::Unsupported(
                    "chat template rendering failed or exceeded its fuel/output limit".into(),
                )
            })?;
        let text = String::from_utf8(output.bytes)
            .map_err(|_| Error::Protocol("template produced invalid UTF-8".into()))?;
        // The model template is responsible for BOS/EOS/control tokens. Adding
        // tokenizer postprocessor tokens here would double-count them.
        let encoding = self
            .tokenizer
            .encode(text, false)
            .map_err(|_| Error::Invalid("tokenizer could not encode prompt".into()))?;
        u64::try_from(encoding.len()).map_err(|_| Error::Limit("token count"))
    }
}
struct BoundedText {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for BoundedText {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("chat template output limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Transformers' chat-template tojson is json.dumps(ensure_ascii=False),
// not an HTML-escaping filter. Its whitespace changes actual BPE counts.
fn hf_tojson(
    value: minijinja::Value,
    args: minijinja::value::Kwargs,
) -> std::result::Result<minijinja::Value, minijinja::Error> {
    use serde::Serialize;
    let indent: Option<usize> = args.get("indent")?;
    let ascii: Option<bool> = args.get("ensure_ascii")?;
    let sort: Option<bool> = args.get("sort_keys")?;
    let separators: Option<Vec<String>> = args.get("separators")?;
    args.assert_all_used()?;
    let value = if sort.unwrap_or(false) {
        let mut value = serde_json::to_value(&value).map_err(|_| {
            minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, "cannot sort JSON")
        })?;
        value.sort_all_objects();
        minijinja::Value::from_serialize(value)
    } else {
        value
    };
    let mut output = Vec::new();
    if let Some(indent) = indent {
        if indent > 16 || separators.is_some() {
            return Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                "unsupported JSON indentation/separators",
            ));
        }
        let indent = " ".repeat(indent);
        value
            .serialize(&mut serde_json::Serializer::with_formatter(
                &mut output,
                serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes()),
            ))
            .map_err(|_| {
                minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    "JSON serialization failed",
                )
            })?;
    } else {
        let separators = separators.unwrap_or_else(|| vec![", ".into(), ": ".into()]);
        if separators.len() != 2 || separators.iter().any(|s| s.len() > 8) {
            return Err(minijinja::Error::new(
                minijinja::ErrorKind::InvalidOperation,
                "invalid JSON separators",
            ));
        }
        struct PythonFormat<'a> {
            item: &'a [u8],
            key: &'a [u8],
        }
        impl serde_json::ser::Formatter for PythonFormat<'_> {
            fn begin_array_value<W: Write + ?Sized>(
                &mut self,
                w: &mut W,
                first: bool,
            ) -> std::io::Result<()> {
                if !first {
                    w.write_all(self.item)
                } else {
                    Ok(())
                }
            }
            fn begin_object_key<W: Write + ?Sized>(
                &mut self,
                w: &mut W,
                first: bool,
            ) -> std::io::Result<()> {
                if !first {
                    w.write_all(self.item)
                } else {
                    Ok(())
                }
            }
            fn begin_object_value<W: Write + ?Sized>(&mut self, w: &mut W) -> std::io::Result<()> {
                w.write_all(self.key)
            }
        }
        value
            .serialize(&mut serde_json::Serializer::with_formatter(
                &mut output,
                PythonFormat {
                    item: separators[0].as_bytes(),
                    key: separators[1].as_bytes(),
                },
            ))
            .map_err(|_| {
                minijinja::Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    "JSON serialization failed",
                )
            })?;
    }
    let output = String::from_utf8(output).expect("JSON is UTF-8");
    if ascii.unwrap_or(false) {
        use std::fmt::Write;
        let mut escaped = String::new();
        for c in output.chars() {
            if c.is_ascii() {
                escaped.push(c);
            } else {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(escaped, "\\u{unit:04x}");
                }
            }
        }
        Ok(minijinja::Value::from_safe_string(escaped))
    } else {
        Ok(minijinja::Value::from_safe_string(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "restai-tokenizer-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn spec(&self, model: Value, template: Value) -> TokenCountingConfig {
            std::fs::write(self.0.join("tokenizer.json"),serde_json::to_vec(&json!({"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"WhitespaceSplit"},"post_processor":null,"decoder":null,"model":model})).unwrap()).unwrap();
            std::fs::write(
                self.0.join("tokenizer_config.json"),
                serde_json::to_vec(&json!({"chat_template":template})).unwrap(),
            )
            .unwrap();
            let spec: TokenizerConfig = serde_json::from_value(
                json!({"id":"t","path":self.0.join("tokenizer.json"),"models":["p/m"]}),
            )
            .unwrap();
            TokenCountingConfig {
                tokenizers: vec![spec],
                ..Default::default()
            }
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn word() -> Value {
        json!({"type":"WordLevel","vocab":{"[UNK]":0,"hello":1,"world":2},"unk_token":"[UNK]"})
    }
    fn count(loaded: &Loaded) -> u64 {
        loaded
            .count(
                CountProtocol::Openai,
                &json!({"model":"p/m","messages":[{"role":"user","content":"hello"}]}),
                "m",
                1024,
            )
            .unwrap()
    }
    #[test]
    fn wordlevel_wordpiece_bpe_and_unigram_use_model_specific_algorithms() {
        for model in [
            word(),
            json!({"type":"WordPiece","vocab":{"[UNK]":0,"hello":1},"unk_token":"[UNK]","continuing_subword_prefix":"##","max_input_chars_per_word":100}),
            json!({"type":"BPE","dropout":1.0,"unk_token":"[UNK]","continuing_subword_prefix":null,"end_of_word_suffix":null,"fuse_unk":false,"byte_fallback":false,"ignore_merges":false,"vocab":{"[UNK]":0,"h":1,"e":2,"l":3,"o":4,"he":5,"hel":6,"hell":7,"hello":8},"merges":[["h","e"],["he","l"],["hel","l"],["hell","o"]]}),
            json!({"type":"Unigram","unk_id":0,"vocab":[["<unk>",0.0],["h",-2.0],["e",-2.0],["l",-2.0],["o",-2.0],["hello",-0.1]],"byte_fallback":false}),
        ] {
            let dir = Directory::new();
            let config = dir.spec(model, json!("{{messages[0].content}}"));
            let prepared = Prepared::prepare(&config, &StateBank::default()).unwrap();
            assert_eq!(count(&prepared.get("p/m").unwrap()), 1);
        }
    }
    #[test]
    fn immutable_artifacts_are_shared_and_content_changes_create_a_new_snapshot() {
        let dir = Directory::new();
        let config = dir.spec(word(), json!("{{messages[0].content}}"));
        let bank = StateBank::default();
        let first = Prepared::prepare(&config, &bank)
            .unwrap()
            .get("p/m")
            .unwrap();
        let same = Prepared::prepare(&config, &bank)
            .unwrap()
            .get("p/m")
            .unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        std::fs::write(
            dir.0.join("tokenizer_config.json"),
            r#"{"chat_template":"{{messages[0].content}} world"}"#,
        )
        .unwrap();
        let next = Prepared::prepare(&config, &bank)
            .unwrap()
            .get("p/m")
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &next));
        assert_eq!(count(&first), 1);
        assert_eq!(count(&next), 2);
    }
    #[test]
    fn hf_json_uses_python_spacing_unicode_and_no_html_escaping() {
        let dir = Directory::new();
        let config = dir.spec(word(), json!("{{ {'x': '<你好>', 'y': [1, 2]} | tojson }}"));
        let loaded = Prepared::prepare(&config, &StateBank::default())
            .unwrap()
            .get("p/m")
            .unwrap();
        let text = loaded
            .environment
            .get_template("chat")
            .unwrap()
            .render(json!({}))
            .unwrap();
        assert_eq!(text, r#"{"x": "<你好>", "y": [1, 2]}"#);
    }
    #[test]
    fn missing_invalid_or_ambiguous_templates_do_not_fall_back_to_character_estimates() {
        let dir = Directory::new();
        for template in [
            Value::Null,
            json!("{% invalid %}"),
            json!([{"name":"a","template":"a"},{"name":"b","template":"b"}]),
        ] {
            let config = dir.spec(word(), template);
            assert!(Prepared::prepare(&config, &StateBank::default()).is_err());
        }
    }
    #[test]
    fn metadata_special_tokens_are_added_and_template_json_preserves_input_key_order() {
        let dir = Directory::new();
        let config = dir.spec(word(), json!("{{bos_token}}{{messages[0].content}}"));
        std::fs::write(
            dir.0.join("tokenizer_config.json"),
            r#"{"bos_token":"<s>","chat_template":"{{bos_token}}{{messages[0].content}}"}"#,
        )
        .unwrap();
        let loaded = Prepared::prepare(&config, &StateBank::default())
            .unwrap()
            .get("p/m")
            .unwrap();
        assert_eq!(count(&loaded), 2);
        let ordered = dir.spec(word(), json!("{{ data | tojson }}"));
        let loaded = Prepared::prepare(&ordered, &StateBank::default())
            .unwrap()
            .get("p/m")
            .unwrap();
        let context: Value = serde_json::from_str(r#"{"data":{"z":1,"a":2}}"#).unwrap();
        assert_eq!(
            loaded
                .environment
                .get_template("chat")
                .unwrap()
                .render(context)
                .unwrap(),
            r#"{"z": 1, "a": 2}"#
        );
    }
}
