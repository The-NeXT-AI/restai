use super::*;
impl RealtimeBridge {
    pub(super) fn openai_client(&mut self, v: Value) -> Result<Duplex> {
        let kind = string(&v, "type")?;
        let allowed: &[&str] = match kind {
            "session.update" => &["type", "event_id", "session"],
            "input_audio_buffer.append" => &["type", "event_id", "audio"],
            "input_audio_buffer.commit" | "input_audio_buffer.clear" => &["type", "event_id"],
            "conversation.item.create" => &["type", "event_id", "item", "previous_item_id"],
            "response.create" => &["type", "event_id", "response"],
            "response.cancel" => &["type", "event_id", "response_id"],
            _ => return reject("unsupported OpenAI event in realtime conversion"),
        };
        fields(&v, allowed)?;
        if kind == "session.update" {
            let setup = self.openai_setup(v["session"].clone())?;
            if setup.is_null() {
                return Ok(Duplex {
                    upstream: vec![],
                    downstream: vec![self.stamp(
                        json!({"type":"session.updated","session":self.openai_session()}),
                    )?],
                });
            }
            return Ok(Duplex {
                upstream: vec![setup],
                downstream: vec![],
            });
        }
        if !self.ready {
            self.queue(v)?;
            let setup = if !self.setup {
                vec![self.openai_setup(json!({}))?]
            } else {
                vec![]
            };
            return Ok(Duplex {
                upstream: setup,
                downstream: vec![],
            });
        }
        let mut out = Duplex::default();
        match kind {
            "input_audio_buffer.append" => {
                if self.inflight || self.committed {
                    return reject(
                        "await response.done or send response.create after commit before appending audio",
                    );
                }
                let encoded = string(&v, "audio")?;
                let data = self.audio(encoded, self.audio_in, true)?;
                if !self.input_open && self.manual {
                    out.upstream
                        .push(json!({"realtimeInput":{"activityStart":{}}}));
                }
                self.input_open = true;
                if !data.is_empty() {
                    out.upstream.push(json!({"realtimeInput":{"audio":{"data":data,"mimeType":"audio/pcm;rate=16000"}}}));
                }
            }
            "input_audio_buffer.commit" => {
                if !self.manual || !self.input_open || self.committed {
                    return reject("translated commit requires an uncommitted manual audio turn");
                }
                let data = self.flush_input()?;
                if !data.is_empty() {
                    out.upstream.push(json!({"realtimeInput":{"audio":{"data":data,"mimeType":"audio/pcm;rate=16000"}}}));
                }
                // Gemini activityEnd starts generation; delay it until response.create.
                self.committed = true;
                out.downstream.push(self.stamp(json!({"type":"input_audio_buffer.committed","item_id":format!("{}-input-{}",self.session_id,self.turn+1),"previous_item_id":null}))?);
            }
            "input_audio_buffer.clear" => {
                if self.input_open {
                    return reject("audio already sent to Gemini cannot be un-sent by clear");
                }
                out.downstream
                    .push(self.stamp(json!({"type":"input_audio_buffer.cleared"}))?);
            }
            "conversation.item.create" => {
                if self.inflight || self.input_open {
                    return reject(
                        "await response.done; text and audio input turns cannot overlap",
                    );
                }
                if v.get("previous_item_id").is_some_and(|id| !id.is_null()) {
                    return reject("history insertion has no equivalent");
                }
                let item = &v["item"];
                match item["type"].as_str() {
                    Some("function_call_output") => {
                        fields(item, &["type", "call_id", "output"])?;
                        let id = string(item, "call_id")?;
                        let name = self.take_tool(id)?;
                        let text = string(item, "output")?;
                        let response = crate::json::from_str::<Value>(text)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({"output":text}));
                        self.tool_results
                            .push(json!({"id":id,"name":name,"response":response}));
                    }
                    Some("message") | None => {
                        fields(item, &["type", "role", "content"])?;
                        if item["role"] != "user" {
                            return reject(
                                "translated item creation accepts current user text, not history edits",
                            );
                        }
                        let mut parts = Vec::new();
                        for c in item["content"]
                            .as_array()
                            .ok_or_else(|| Error::Invalid("item.content must be an array".into()))?
                        {
                            fields(c, &["type", "text"])?;
                            if c["type"] != "input_text" {
                                return reject("use input_audio_buffer for translated audio");
                            }
                            parts.push(json!({"text":string(c,"text")?}));
                        }
                        if parts.is_empty() {
                            return reject("empty realtime message");
                        }
                        out.upstream.push(json!({"clientContent":{"turns":[{"role":"user","parts":parts}],"turnComplete":false}}));
                    }
                    _ => return reject("unsupported translated conversation item"),
                }
                let mut acknowledged = item.clone();
                acknowledged["id"] =
                    json!(format!("{}-input-item-{}", self.session_id, self.event + 1));
                acknowledged["status"] = json!("completed");
                out.downstream.push(self.stamp(json!({"type":"conversation.item.created","previous_item_id":null,"item":acknowledged}))?);
            }
            "response.create" => {
                if self.inflight {
                    return reject("one translated response may run at a time");
                }
                let mut response = v.get("response").cloned().unwrap_or_else(|| json!({}));
                if !self.strict_conversion
                    && let Some(obj) = response.as_object_mut()
                {
                    for key in ["temperature", "top_p", "metadata", "include"] {
                        obj.remove(key);
                    }
                }
                fields(
                    &response,
                    &[
                        "max_output_tokens",
                        "output_modalities",
                        "conversation",
                        "instructions",
                        "tool_choice",
                    ],
                )?;
                if response.get("conversation").is_some_and(|v| v != "auto") {
                    return reject("out-of-band responses require native Realtime");
                }
                for (key, default) in [
                    ("output_modalities", json!(["audio"])),
                    ("instructions", Value::Null),
                    ("tool_choice", json!("auto")),
                ] {
                    if response
                        .get(key)
                        .is_some_and(|v| v != self.source_session.get(key).unwrap_or(&default))
                    {
                        return reject("response parameters differ from immutable Gemini setup");
                    }
                }
                if let Some(cap) = response.get("max_output_tokens") {
                    let effective = if cap == "inf" {
                        self.output_limit
                    } else {
                        let value = cap
                            .as_u64()
                            .filter(|v| *v > 0)
                            .ok_or_else(|| Error::Invalid("invalid max_output_tokens".into()))?;
                        Some(value.min(self.output_limit.unwrap_or(u64::MAX)))
                    };
                    if self.source_session["max_output_tokens"].as_u64() != effective {
                        return reject(
                            "per-response cap differs from immutable Gemini setup; set session max_output_tokens first",
                        );
                    }
                }
                if !self.tools.is_empty() {
                    return reject(
                        "return every outstanding parallel tool result before response.create",
                    );
                }
                self.cancelled = false;
                let mut started = Vec::new();
                self.begin_output(&mut started)?;
                for event in started {
                    out.downstream.push(self.stamp(event)?);
                }
                if !self.tool_results.is_empty() {
                    out.upstream.push(json!({"toolResponse":{"functionResponses":std::mem::take(&mut self.tool_results)}}));
                } else if self.input_open {
                    if !self.committed {
                        return reject("commit audio before explicit response.create");
                    }
                    out.upstream
                        .push(json!({"realtimeInput":{"activityEnd":{}}}));
                    self.input_open = false;
                    self.committed = false;
                } else {
                    out.upstream
                        .push(json!({"clientContent":{"turnComplete":true}}));
                }
            }
            "response.cancel" => {
                if v.get("response_id")
                    .is_some_and(|id| id.as_str() != Some(self.response_id().as_str()))
                {
                    return reject(
                        "response.cancel ID does not belong to the active translated response",
                    );
                }
                if !self.inflight {
                    return reject("no translated response to cancel");
                }
                // No pretend provider cancellation: suppress further output but keep real usage/terminal.
                self.cancelled = true;
            }
            _ => return reject("unsupported OpenAI event in realtime conversion"),
        }
        Ok(out)
    }
    pub(super) fn openai_server(&mut self, v: Value) -> Result<Duplex> {
        let kind = string(&v, "type")?;
        if kind.starts_with("response.") && kind != "response.created" && kind != "response.done" {
            if !self.active {
                return reject("provider content outside an active translated response");
            }
            if v.get("response_id")
                .is_some_and(|id| id.as_str() != self.native_response.as_deref())
            {
                return reject(
                    "provider content response ID does not belong to the active response",
                );
            }
        }
        let mut out = Vec::new();
        match kind {
            "session.created" => {},
            "session.updated" => {
                if v.pointer("/session/model").is_some_and(|m|m.as_str()!=Some(&self.model))
                    || v.pointer("/session/audio/input/turn_detection").is_some_and(|m|!m.is_null()) {
                    return reject("provider did not acknowledge fixed model/manual-turn setup");
                }
                if self.setup && !self.ready {
                    self.ready=true;
                    out.push(json!({"setupComplete":{}}));
                    let mut pending=self.drain()?;
                    pending.downstream.splice(0..0,out);
                    return Ok(pending);
                }
            },
            "response.created" => {
                if self.active || !self.inflight {return reject("overlapping or unsolicited upstream response");}
                let id=string(&v["response"],"id")?;
                if id.is_empty() || id.len()>256 || self.native_completed.contains_key(id) {return reject("invalid or replayed provider response ID");}
                self.native_response=Some(id.into());self.active=true;self.cancelled=false;
                self.emitted_tools.clear();self.tool_order.clear();
            },
            "response.output_audio.delta" => {
                let data=string(&v,"delta")?;
                STANDARD.decode(data).map_err(|_|Error::Protocol("invalid provider audio base64".into()))?;
                out.push(json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":data}}]}}}));
            },
            "response.output_text.delta" => out.push(json!({"serverContent":{"modelTurn":{"role":"model","parts":[{"text":string(&v,"delta")?}]}}})),
            "response.output_audio_transcript.delta" => out.push(json!({"serverContent":{"outputTranscription":{"text":string(&v,"delta")?}}})),
            "conversation.item.input_audio_transcription.delta" => return reject("input transcription is not enabled on converted sessions"),
            "response.output_item.added" => {
                let item=&v["item"];
                if item["type"]=="function_call" {
                    let id=string(item,"call_id")?;let name=string(item,"name")?;self.tool(id,name)?;
                    let item_id=string(item,"id")?.to_owned();
                    if item_id.is_empty() || item_id.len()>256 || self.emitted_tools.contains_key(&item_id) {return reject("duplicate or excessive tool item ID");}
                    if item.get("arguments").is_some_and(|v|v!="") {return reject("tool item must start with empty arguments");}
                    self.tool_order.push(item_id.clone());self.emitted_tools.insert(item_id,item.clone());
                } else if item["type"]!="message" {return reject("provider output item has no realtime conversion");}
            },
            "response.function_call_arguments.delta" => {
                let id=string(&v,"item_id")?;let delta=string(&v,"delta")?;self.retain(delta.len())?;
                let item=self.emitted_tools.get_mut(id).ok_or_else(||Error::Protocol("tool delta before tool item".into()))?;
                if item["status"]=="completed" {return reject("tool arguments after completion");}
                let mut text=item["arguments"].as_str().unwrap_or("").to_owned();text.push_str(delta);item["arguments"]=json!(text);
            },
            "response.output_item.done" => {
                let item=&v["item"];
                if item["type"]=="function_call" {
                    let id=string(item,"id")?;
                    let old=self.emitted_tools.get(id).ok_or_else(||Error::Protocol("unknown completed tool item".into()))?;
                    if old["status"]=="completed" || old["call_id"]!=item["call_id"] || old["name"]!=item["name"] || old["arguments"]!=item["arguments"] {return reject("conflicting realtime tool identity");}
                    let args:Value=crate::json::from_str(string(item,"arguments")?)?;
                    if !args.is_object(){return reject("function arguments must be a JSON object");}
                    self.emitted_tools.get_mut(id).expect("owned tool")["status"]=json!("completed");
                    out.push(json!({"toolCall":{"functionCalls":[{"id":item["call_id"],"name":item["name"],"args":args}]}}));
                } else if item["type"]!="message" {return reject("unknown completed realtime output item");}
            },
            "response.done" => {
                let response=&v["response"];let id=string(response,"id")?;
                let usage=response.get("usage").filter(|v|!v.is_null()).map(super::super::openai_realtime_usage).transpose()?;
                if let Some((old,status))=self.native_completed.get(id) {
                    if *old!=usage || response["status"].as_str()!=Some(status.as_str()) {return reject("conflicting provider terminal replay");}
                    return Ok(Duplex::default());
                }
                if !self.active || self.native_response.as_deref()!=Some(id) {return reject("unsolicited provider terminal response ID");}
                if self.native_completed.len()>=4096 {return Err(Error::Limit("realtime response IDs"));}
                if self.emitted_tools.values().any(|item|item["status"]!="completed") {return reject("response ended with an unfinished tool call");}
                let cancelled=response["status"]=="cancelled";
                if !cancelled && response["status"]!="completed" {return reject("incomplete/failed OpenAI response has no successful Gemini turn mapping");}
                let mut terminal=json!({});
                if let Some(usage)=&usage {terminal["usageMetadata"]=google_usage(usage.clone())?;}
                if self.tools.is_empty() {terminal["serverContent"]=json!({"interactionStatus":"IDLE","turnComplete":true,"interrupted":cancelled});}
                if terminal.as_object().is_some_and(|v|!v.is_empty()) {out.push(terminal);}
                self.native_completed.insert(id.into(),(usage,string(response,"status")?.into()));self.native_response=None;
                self.active=false;self.inflight=false;self.emitted_tools.clear();self.tool_order.clear();
                let mut queued=self.drain()?;queued.downstream.splice(0..0,out);return Ok(queued);
            },
            "input_audio_buffer.speech_started" | "input_audio_buffer.speech_stopped" => return reject("unexpected VAD on a manual translated session"),
            "error" => return Err(Error::Protocol("upstream realtime error".into())),
            // These delimiters carry no content beyond mapped delta/item/end events.
            "rate_limits.updated" | "input_audio_buffer.committed" | "input_audio_buffer.cleared" | "conversation.item.created" | "conversation.item.added" | "conversation.item.done" |
            "response.content_part.added" | "response.content_part.done" | "response.output_audio.done" | "response.output_text.done" | "response.output_audio_transcript.done" | "response.function_call_arguments.done" => {},
            _ => return reject("unmapped OpenAI server event in realtime conversion"),
        }
        Ok(Duplex {
            upstream: vec![],
            downstream: out,
        })
    }
}
