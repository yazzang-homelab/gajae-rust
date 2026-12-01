//! `act`·`run` 동작과 단계 검증(원본 `tools/browser/actions.ts`의 `validateActionStep`·`compileActionSteps`, `browser.ts`의 `#act`·`#run`).

use super::*;

/// 원본 `validateActionStep`(`actions.ts:63-96`). 오류 글자는 원본과 같다.
fn validate_step(s: &Value, index: usize) -> Option<String> {
    let verb = s["verb"].as_str().unwrap_or("");
    let at = format!("actions[{index}] ({verb})");
    let blank = |k: &str| s[k].as_str().is_none_or(|v| v.trim().is_empty());
    let has = |k: &str| !s[k].is_null();
    let id_or_selector = !has("id") && blank("selector");
    match verb {
        "navigate" if blank("url") => Some(format!("{at}: 'url' is required")),
        "click" if id_or_selector => Some(format!("{at}: 'id' or 'selector' is required")),
        "type" if id_or_selector => Some(format!("{at}: 'id' or 'selector' is required")),
        "type" if !has("text") => Some(format!("{at}: 'text' is required")),
        "fill" if blank("selector") => Some(format!("{at}: 'selector' is required")),
        "fill" if !has("value") => Some(format!("{at}: 'value' is required")),
        "select" if blank("selector") => Some(format!("{at}: 'selector' is required")),
        "select" if s["values"].as_array().is_none_or(Vec::is_empty) => Some(format!("{at}: 'values' is required")),
        "press" if blank("key") => Some(format!("{at}: 'key' is required")),
        "scroll" if !has("dx") && !has("dy") => Some(format!("{at}: 'dx' or 'dy' is required")),
        "wait" if blank("selector") && !has("ms") => Some(format!("{at}: 'selector' or 'ms' is required")),
        _ => None,
    }
}

fn opt_str(v: &Value) -> Value {
    if v.is_null() { Value::Null } else { v.clone() }
}

impl BrowserTool {
    pub(super) async fn run(&self, name: &str, args: &Value, details: &mut Map<String, Value>) -> Result<ToolResult, ToolError> {
        if args["code"].as_str().is_none_or(|c| c.trim().is_empty()) {
            return Err(ToolError::new("Missing required parameter 'code' for action 'run'."));
        }
        let st = state().lock().await;
        let Some(tab) = st.tabs.get(name) else { return Err(ToolError::new(format!("Tab {} is not alive. Reopen it.", json!(name)))) };
        details.insert("browser".into(), json!("headless"));
        details.insert("url".into(), json!(tab.url));
        Err(ToolError::new("browser action 'run' executes JavaScript with puppeteer, which gjcn does not support. Use action 'act' with structured steps."))
    }

    pub(super) async fn act(&self, name: &str, args: &Value, details: &mut Map<String, Value>, timeout: Duration, ctx: &ToolContext) -> Result<ToolResult, ToolError> {
        let steps = args["actions"].as_array().cloned().unwrap_or_default();
        if steps.is_empty() {
            return Err(ToolError::new("Missing required parameter 'actions' for action 'act'."));
        }
        let mut st = state().lock().await;
        let Some(tab) = st.tabs.get_mut(name) else { return Err(ToolError::new(format!("No tab named {}. Open it first with action 'open'.", json!(name)))) };
        details.insert("browser".into(), json!("headless"));
        details.insert("url".into(), json!(tab.url));
        for (i, s) in steps.iter().enumerate() {
            if let Some(e) = validate_step(s, i) {
                return Err(ToolError::new(e));
            }
        }
        tab.timeout = timeout;
        let mut displays: Vec<UserContentBlock> = Vec::new();
        let mut shots: Vec<Value> = Vec::new();
        let work = run_steps(tab, &steps, &mut displays, &mut shots, ctx);
        let outcome = tokio::select! {
            r = tokio::time::timeout(timeout, work) => r.map_err(|_| format!("Browser code execution timed out after {}ms", timeout.as_millis())).and_then(|r| r),
            () = ctx.cancel.cancelled() => Err("Operation aborted".to_string()),
        };
        // 시간이 지났거나 취소됐어도 탭 정보는 갱신한다(원본 `#postReadyInfo`는 성공 때만이지만 상태 표시는 같다).
        let results = outcome.map_err(ToolError::new)?;
        tab.refresh_info().await;
        if !shots.is_empty() {
            details.insert("screenshots".into(), Value::Array(shots));
        }
        let mut content: Vec<UserContentBlock> = displays
            .into_iter()
            .map(|b| match b {
                UserContentBlock::Text(t) => UserContentBlock::text(wrap_untrusted_content(&t.text)),
                other => other,
            })
            .collect();
        content.push(UserContentBlock::text(wrap_untrusted_content(&stringify(&results))));
        let text_only: Vec<String> = content.iter().filter_map(|c| if let UserContentBlock::Text(t) = c { Some(t.text.clone()) } else { None }).collect();
        details.insert("result".into(), json!(text_only.join("\n")));
        Ok(ToolResult { content, details: None, is_error: false, body_truncation_footer: None })
    }
}

/// 원본 `stringifyReturnValue`: 2칸 들여쓴 JSON, 256 KiB 글자 상한.
fn stringify(v: &Value) -> String {
    const CAP: usize = 256 * 1024;
    let text = serde_json::to_string_pretty(v).unwrap_or_default();
    if text.encode_utf16().count() <= CAP {
        return text;
    }
    let head: String = text.chars().take(CAP).collect();
    format!("{head}\n\n[Browser return value truncated: {} chars exceeds the {CAP}-char cap.]", text.encode_utf16().count())
}

async fn run_steps(tab: &mut Tab, steps: &[Value], displays: &mut Vec<UserContentBlock>, shots: &mut Vec<Value>, _ctx: &ToolContext) -> R<Value> {
    let mut results = Vec::new();
    for s in steps {
        let verb = s["verb"].as_str().unwrap_or("");
        let id = s["id"].as_u64();
        let selector = s["selector"].as_str();
        let r = match verb {
            "navigate" => {
                tab.goto(s["url"].as_str().unwrap_or(""), s["wait_until"].as_str().unwrap_or("load")).await?;
                json!({"verb": "navigate", "url": s["url"]})
            }
            "click" => {
                if let Some(i) = id {
                    let obj = tab.id_object(i).await?;
                    tab.click_object(&obj).await?;
                } else {
                    tab.click(selector.unwrap_or("")).await?;
                }
                json!({"verb": "click", "id": opt_str(&s["id"]), "selector": opt_str(&s["selector"])})
            }
            "type" => {
                let text = s["text"].as_str().unwrap_or("");
                if let Some(i) = id {
                    let obj = tab.id_object(i).await?;
                    tab.type_object(&obj, text).await?;
                } else {
                    tab.type_into(selector.unwrap_or(""), text).await?;
                }
                json!({"verb": "type", "id": opt_str(&s["id"]), "selector": opt_str(&s["selector"])})
            }
            "fill" => {
                tab.fill(selector.unwrap_or(""), s["value"].as_str().unwrap_or("")).await?;
                json!({"verb": "fill", "selector": s["selector"]})
            }
            "select" => {
                let values: Vec<String> = s["values"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
                json!({"verb": "select", "selected": tab.select(selector.unwrap_or(""), &values).await?})
            }
            "press" => {
                tab.press(s["key"].as_str().unwrap_or(""), selector).await?;
                json!({"verb": "press", "key": s["key"]})
            }
            "scroll" => {
                let (dx, dy) = (s["dx"].as_f64().unwrap_or(0.0), s["dy"].as_f64().unwrap_or(0.0));
                tab.scroll(dx, dy).await?;
                json!({"verb": "scroll", "dx": num(dx), "dy": num(dy)})
            }
            "back" => {
                tab.back().await?;
                json!({"verb": "back"})
            }
            "wait" => {
                if let Some(sel) = selector {
                    tab.wait_for(sel).await?;
                } else {
                    tokio::time::sleep(Duration::from_millis(s["ms"].as_f64().unwrap_or(0.0).max(0.0) as u64)).await;
                }
                json!({"verb": "wait", "selector": opt_str(&s["selector"]), "ms": opt_str(&s["ms"])})
            }
            "observe" => json!({"verb": "observe", "observation": tab.observe(s["viewport_only"] == true, s["include_all"] == true).await?}),
            "extract" => return Err("browser verb 'extract' (Readability content extraction) is not supported by gjcn. Use 'observe' or the read tool with a URL.".into()),
            "screenshot" => {
                let info = shot::capture(tab, displays).await?;
                shots.push(info);
                json!({"verb": "screenshot"})
            }
            other => return Err(format!("Unknown browser action verb: {other}")),
        };
        results.push(r);
    }
    Ok(Value::Array(results))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 단계_검증_글이_원본과_같다() {
        assert_eq!(validate_step(&json!({"verb": "navigate"}), 0).as_deref(), Some("actions[0] (navigate): 'url' is required"));
        assert_eq!(validate_step(&json!({"verb": "click"}), 2).as_deref(), Some("actions[2] (click): 'id' or 'selector' is required"));
        assert_eq!(validate_step(&json!({"verb": "type", "selector": "#a"}), 0).as_deref(), Some("actions[0] (type): 'text' is required"));
        assert_eq!(validate_step(&json!({"verb": "scroll"}), 0).as_deref(), Some("actions[0] (scroll): 'dx' or 'dy' is required"));
        assert_eq!(validate_step(&json!({"verb": "wait", "ms": 0}), 0), None);
        assert_eq!(validate_step(&json!({"verb": "click", "id": 0}), 0), None);
        assert_eq!(validate_step(&json!({"verb": "select", "selector": "s", "values": []}), 0).as_deref(), Some("actions[0] (select): 'values' is required"));
    }

    #[test]
    fn 반환값은_두칸_들여쓴_json이다() {
        assert_eq!(stringify(&json!([{"verb": "back"}])), "[\n  {\n    \"verb\": \"back\"\n  }\n]");
    }
}
