use super::*;
impl RealtimeBridge {
    pub(super) fn gemini_client(&mut self, mut v: Value) -> Result<Duplex> {
        crate::protocol::normalize_generate_content(&mut v)?;
        fields(
            &v,
            &["setup", "clientContent", "realtimeInput", "toolResponse"],
        )?;
        if v.as_object().expect("object").len() != 1 {
            return reject("Gemini client frames must carry exactly one operation");
        }
        if let Some(setup) = v.get("setup") {
            return Ok(Duplex {
                upstream: vec![self.gemini_setup(setup.clone())?],
                downstream: vec![],
            });
        }
        if !self.setup {
            return reject("Gemini setup must be first");
        }
        if !self.ready {
            self.queue(v)?;
            return Ok(Duplex::default());
        }
        let mut out = Vec::new();
        if let Some(content) = v.get("clientContent") {
            if self.inflight || self.input_open {
                return reject("await the previous translated turn before clientContent");
            }
            fields(content, &["turns", "turnComplete"])?;
            if let Some(turns) = content.get("turns") {
                let turns = turns
                    .as_array()
                    .ok_or_else(|| Error::Invalid("turns must be an array".into()))?;
                if turns.len() > 1 {
                    return reject(
                        "translated clientContent accepts one current user turn, not history replacement",
                    );
                }
                for turn in turns {
                    fields(turn, &["role", "parts"])?;
                    if turn["role"] != "user" {
                        return reject("translated content must have user role");
                    }
                    let mut parts = Vec::new();
                    for p in turn["parts"]
                        .as_array()
                        .ok_or_else(|| Error::Invalid("turn.parts required".into()))?
                    {
                        fields(p, &["text"])?;
                        parts.push(json!({"type":"input_text","text":string(p,"text")?}));
                    }
                    if parts.is_empty() {
                        return reject("empty user turn");
                    }
                    out.push(json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":parts}}));
                }
            }
            if content["turnComplete"] == true {
                out.push(json!({"type":"response.create"}));
                self.inflight = true;
            } else if content.get("turnComplete").is_some_and(|v| !v.is_boolean()) {
                return reject("turnComplete must be boolean");
            }
        } else if let Some(input) = v.get("realtimeInput") {
            fields(
                input,
                &[
                    "audio",
                    "text",
                    "activityStart",
                    "activityEnd",
                    "audioStreamEnd",
                ],
            )?;
            if input
                .get("audioStreamEnd")
                .is_some_and(|flag| flag != false)
            {
                return reject(
                    "audioStreamEnd is not an explicit translated response boundary; use activityEnd",
                );
            }
            if input.get("activityStart").is_some() {
                if !self.manual || self.inflight || self.input_open {
                    return reject(
                        "activityStart requires an idle manual turn; wait for cancellation/response completion",
                    );
                }
                if input["activityStart"] != json!({}) {
                    return reject("activityStart must be an empty object");
                }
                self.input_open = true;
            }
            if let Some(audio) = input.get("audio") {
                fields(audio, &["data", "mimeType"])?;
                if self.manual && !self.input_open {
                    return reject("manual audio requires activityStart first");
                }
                let format = settings::pcm_mime(string(audio, "mimeType")?)?;
                let data = self.audio(string(audio, "data")?, format, true)?;
                if !data.is_empty() {
                    out.push(json!({"type":"input_audio_buffer.append","audio":data}));
                }
            }
            if input.get("text").is_some() {
                return reject("use clientContent for explicit text response boundaries");
            }
            if input.get("activityEnd").is_some() {
                if !self.manual || !self.input_open {
                    return reject("activityEnd without manual activityStart");
                }
                if input["activityEnd"] != json!({}) {
                    return reject("activityEnd must be an empty object");
                }
                let data = self.flush_input()?;
                if !data.is_empty() {
                    out.push(json!({"type":"input_audio_buffer.append","audio":data}));
                }
                out.push(json!({"type":"input_audio_buffer.commit"}));
                out.push(json!({"type":"response.create"}));
                self.input_open = false;
                self.inflight = true;
            }
        } else if let Some(response) = v.get("toolResponse") {
            fields(response, &["functionResponses"])?;
            if self.inflight {
                self.queue(v)?;
                return Ok(Duplex::default());
            }
            let responses = response["functionResponses"]
                .as_array()
                .ok_or_else(|| Error::Invalid("functionResponses must be an array".into()))?;
            if responses.is_empty() || responses.len() > 64 {
                return reject("invalid function response batch");
            }
            for r in responses {
                fields(r, &["id", "name", "response"])?;
                let id = string(r, "id")?;
                let name = self.take_tool(id)?;
                if r.get("name").is_some_and(|v| v.as_str() != Some(&name)) {
                    return reject("tool response name conflicts with call ID");
                }
                if !r["response"].is_object() {
                    return reject("function response must be an object");
                }
                out.push(json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":id,"output":crate::json::to_string(&r["response"])?}}));
            }
            if !self.tools.is_empty() {
                return reject("return every outstanding parallel tool result together");
            }
            out.push(json!({"type":"response.create"}));
            self.inflight = true;
        }
        Ok(Duplex {
            upstream: out,
            downstream: vec![],
        })
    }
    pub(super) fn gemini_server(&mut self, v: Value) -> Result<Duplex> {
        fields(
            &v,
            &[
                "setupComplete",
                "serverContent",
                "toolCall",
                "toolCallCancellation",
                "usageMetadata",
                "voiceActivity",
                "voiceActivityDetectionSignal",
            ],
        )?;
        let mut result = Duplex::default();
        let out = &mut result.downstream;
        let mut terminal = false;
        if v.get("setupComplete").is_some() {
            if !self.setup || self.ready {
                return reject("unsolicited or duplicate Gemini setupComplete");
            }
            self.ready = true;
            out.push(json!({"type":"session.updated","session":self.openai_session()}));
            let pending = self.drain()?;
            result.upstream.extend(pending.upstream);
            out.extend(pending.downstream);
        }
        if let Some(content) = v.get("serverContent") {
            fields(
                content,
                &[
                    "modelTurn",
                    "turnComplete",
                    "generationComplete",
                    "interactionStatus",
                    "interrupted",
                    "outputTranscription",
                ],
            )?;
            if let Some(turn) = content.get("modelTurn") {
                if !self.inflight {
                    return reject("unsolicited translated model output");
                }
                self.handoff = false;
                fields(turn, &["role", "parts"])?;
                if turn.get("role").is_some_and(|v| v != "model") {
                    return reject("unexpected Gemini modelTurn role");
                }
                for part in turn["parts"]
                    .as_array()
                    .ok_or_else(|| Error::Protocol("modelTurn.parts required".into()))?
                {
                    fields(part, &["text", "inlineData", "thought", "thoughtSignature"])?;
                    if part.get("text").is_some() && part.get("inlineData").is_some() {
                        return reject("ambiguous Gemini realtime part");
                    }
                    if part["thought"] == true || part.get("thoughtSignature").is_some() {
                        return reject("realtime reasoning/signature output has no safe mapping");
                    }
                    if part.get("text").is_some() {
                        self.begin_message(out, false)?;
                        let text = string(part, "text")?;
                        if !self.cancelled {
                            self.retain(text.len())?;
                            self.response_text.push_str(text);
                            out.push(json!({"type":"response.output_text.delta","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"delta":text}));
                        }
                    } else if let Some(audio) = part.get("inlineData") {
                        self.begin_message(out, true)?;
                        fields(audio, &["data", "mimeType"])?;
                        let format = settings::pcm_mime(string(audio, "mimeType")?)?;
                        let data = self.audio(string(audio, "data")?, format, false)?;
                        if !data.is_empty() && !self.cancelled {
                            out.push(json!({"type":"response.output_audio.delta","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"delta":data}));
                        }
                    } else {
                        return reject("empty or unknown Gemini realtime part");
                    }
                }
            }
            if let Some(transcript) = content.get("outputTranscription") {
                fields(transcript, &["text", "finished"])?;
                let text = string(transcript, "text")?;
                self.begin_message(out, true)?;
                if !self.cancelled {
                    self.retain(text.len())?;
                    self.response_text.push_str(text);
                    out.push(json!({"type":"response.output_audio_transcript.delta","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"delta":text}));
                }
            }
            if content["interrupted"] == true {
                self.cancelled = true;
            }
            terminal = super::super::gemini_turn_finished(&v)?;
        }
        if let Some(call) = v.get("toolCall") {
            if !self.inflight || self.cancelled || self.strict {
                return reject(
                    "unsolicited, cancelled or funded Gemini tool call requires native handling",
                );
            }
            fields(call, &["functionCalls"])?;
            self.begin_output(out)?;
            let calls = call["functionCalls"]
                .as_array()
                .ok_or_else(|| Error::Protocol("functionCalls required".into()))?;
            if calls.is_empty() || calls.len() > 32 {
                return reject("invalid realtime tool batch");
            }
            for f in calls {
                fields(f, &["id", "name", "args"])?;
                let id = string(f, "id")?;
                let name = string(f, "name")?;
                self.tool(id, name)?;
                if !f["args"].is_object() {
                    return reject("function arguments must be an object");
                }
                let args = crate::json::to_string(&f["args"])?;
                let index = self.tool_order.len() + usize::from(self.output_started);
                let item = json!({"id":format!("{}-tool-{id}",self.response_id()),"type":"function_call","call_id":id,"name":name,"arguments":args,"status":"completed"});
                out.push(json!({"type":"response.output_item.added","response_id":self.response_id(),"output_index":index,"item":{"id":item["id"],"type":"function_call","call_id":id,"name":name,"arguments":"","status":"in_progress"}}));
                out.push(json!({"type":"response.function_call_arguments.delta","response_id":self.response_id(),"item_id":item["id"],"output_index":index,"call_id":id,"delta":args}));
                out.push(json!({"type":"response.function_call_arguments.done","response_id":self.response_id(),"item_id":item["id"],"output_index":index,"call_id":id,"arguments":args}));
                out.push(json!({"type":"response.output_item.done","response_id":self.response_id(),"output_index":index,"item":item}));
                self.tool_order.push(id.into());
                self.emitted_tools.insert(id.into(), item);
            }
            // A tool handoff is not final billable usage; never invent zero-token usage.
            out.extend(self.finish_openai(None, false)?);
            self.handoff = true;
        }
        if v.get("toolCallCancellation").is_some() {
            return reject("tool cancellation requires native Gemini handling");
        }
        if v.get("voiceActivity").is_some() || v.get("voiceActivityDetectionSignal").is_some() {
            return reject(
                "Gemini voice activity metadata cannot currently preserve OpenAI audio offsets",
            );
        }
        // Only same-frame usage is attached to the client terminal. Earlier periodic
        // snapshots are NOT proof of final usage. The runtime meter drains later evidence.
        let usage = v
            .get("usageMetadata")
            .map(super::super::gemini_usage)
            .transpose()?;
        if terminal && !self.handoff && (self.inflight || self.active) {
            if let Some(mut converter) = self.output_converter.take() {
                let data = STANDARD.encode(converter.finish()?);
                if !data.is_empty() && !self.cancelled {
                    out.push(json!({"type":"response.output_audio.delta","response_id":self.response_id(),"item_id":self.item_id(),"output_index":0,"content_index":0,"delta":data}));
                }
            }
            out.extend(self.finish_openai(usage, false)?);
        }
        Ok(result)
    }
}
