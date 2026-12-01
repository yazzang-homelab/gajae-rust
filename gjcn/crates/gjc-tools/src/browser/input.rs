//! 탭의 입력·관찰 동작: 입력·채우기·키·스크롤·선택·관찰(`tab-worker.ts`의 `type`·`fill`·`press`·`scroll`·`#select`·`#collectObservation`).

use serde_json::{Value, json};

use super::ax::{self, Tree};
use super::tab::{R, Tab};

/// 키 정의: (key, code, windowsVirtualKeyCode, text). puppeteer 미국 자판 배열의 일부.
fn key_def(key: &str) -> Option<(String, String, i64, String)> {
    let named = |k: &str, c: &str, vk: i64, t: &str| Some((k.to_string(), c.to_string(), vk, t.to_string()));
    match key {
        "Enter" => named("Enter", "Enter", 13, "\r"),
        "Tab" => named("Tab", "Tab", 9, "\t"),
        "Escape" => named("Escape", "Escape", 27, ""),
        "Backspace" => named("Backspace", "Backspace", 8, ""),
        "Delete" => named("Delete", "Delete", 46, ""),
        "ArrowLeft" => named("ArrowLeft", "ArrowLeft", 37, ""),
        "ArrowUp" => named("ArrowUp", "ArrowUp", 38, ""),
        "ArrowRight" => named("ArrowRight", "ArrowRight", 39, ""),
        "ArrowDown" => named("ArrowDown", "ArrowDown", 40, ""),
        "Home" => named("Home", "Home", 36, ""),
        "End" => named("End", "End", 35, ""),
        "PageUp" => named("PageUp", "PageUp", 33, ""),
        "PageDown" => named("PageDown", "PageDown", 34, ""),
        " " | "Space" => named(" ", "Space", 32, " "),
        k if k.chars().count() == 1 => {
            let c = k.chars().next()?;
            if !c.is_ascii() {
                return None;
            }
            let upper = c.to_ascii_uppercase();
            let (code, vk) = if c.is_ascii_alphabetic() { (format!("Key{upper}"), upper as i64) } else if c.is_ascii_digit() { (format!("Digit{c}"), c as i64) } else { (String::new(), c as i64) };
            Some((k.to_string(), code, vk, k.to_string()))
        }
        _ => None,
    }
}

impl Tab {
    async fn press_key(&self, key: &str) -> R<()> {
        let Some((k, code, vk, text)) = key_def(key) else { return Err(format!("Unknown key: \"{key}\"")) };
        let mut down = json!({"type": if text.is_empty() { "rawKeyDown" } else { "keyDown" }, "key": k, "code": code, "windowsVirtualKeyCode": vk});
        if !text.is_empty() {
            down["text"] = json!(text);
            down["unmodifiedText"] = json!(text);
        }
        self.cmd("Input.dispatchKeyEvent", down).await?;
        self.cmd("Input.dispatchKeyEvent", json!({"type": "keyUp", "key": k, "code": code, "windowsVirtualKeyCode": vk})).await?;
        Ok(())
    }

    /// `keyboard.type`: 자판에 있는 글자는 키 입력으로, 없는 글자(한글 등)는 글자 삽입으로.
    async fn type_text(&self, text: &str) -> R<()> {
        for ch in text.chars() {
            let s = if ch == '\n' { "Enter".to_string() } else { ch.to_string() };
            if key_def(&s).is_some() {
                self.press_key(&s).await?;
            } else {
                self.cmd("Input.insertText", json!({"text": ch.to_string()})).await?;
            }
        }
        Ok(())
    }

    pub async fn type_into(&self, selector: &str, text: &str) -> R<()> {
        let obj = self.wait_for(selector).await?;
        self.type_object(&obj, text).await
    }

    pub(super) async fn type_object(&self, obj: &str, text: &str) -> R<()> {
        self.call_on(obj, "function(){ this.focus(); }", vec![]).await?;
        self.type_text(text).await
    }

    /// `locator.fill`: 글 입력 칸은 비우고 입력하고, `<select>`는 값을 고르고, 그 밖의 칸은 값을 넣고 이벤트를 낸다.
    pub async fn fill(&self, selector: &str, value: &str) -> R<()> {
        let obj = self.wait_for(selector).await?;
        let kind = self
            .call_on(&obj, "function(){ const t=this.tagName; if(t==='SELECT')return 'select'; if(t==='TEXTAREA')return 'text'; if(t==='INPUT'){ const ty=(this.type||'text').toLowerCase(); return ['button','checkbox','file','hidden','image','radio','reset','submit'].includes(ty)?'unsupported':(['color','date','datetime-local','month','range','time','week'].includes(ty)?'value':'text'); } return this.isContentEditable?'editable':'unsupported'; }", vec![])
            .await?;
        match kind.as_str().unwrap_or("") {
            "select" | "value" => {
                self.call_on(&obj, "function(v){ this.value=v; this.dispatchEvent(new Event('input',{bubbles:true})); this.dispatchEvent(new Event('change',{bubbles:true})); }", vec![json!(value)]).await?;
            }
            "text" => {
                self.call_on(&obj, "function(){ this.focus(); this.select && this.select(); }", vec![]).await?;
                self.press_key("Backspace").await?;
                self.type_text(value).await?;
            }
            "editable" => {
                self.call_on(&obj, "function(){ this.focus(); this.textContent=''; }", vec![]).await?;
                self.type_text(value).await?;
            }
            _ => return Err("Element cannot be filled".into()),
        }
        Ok(())
    }

    pub async fn press(&self, key: &str, selector: Option<&str>) -> R<()> {
        if let Some(sel) = selector {
            let obj = self.wait_for(sel).await?;
            self.call_on(&obj, "function(){ this.focus(); }", vec![]).await?;
        }
        self.press_key(key).await
    }

    pub async fn scroll(&self, dx: f64, dy: f64) -> R<()> {
        self.cmd("Input.dispatchMouseEvent", json!({"type": "mouseWheel", "x": self.mouse.0, "y": self.mouse.1, "deltaX": dx, "deltaY": dy})).await?;
        Ok(())
    }

    /// 원본 `#select`(940-975)의 JS 그대로.
    pub async fn select(&self, selector: &str, values: &[String]) -> R<Value> {
        let obj = self.wait_for(selector).await?;
        self.call_on(&obj, r#"function(vals){
          if (this.tagName !== 'SELECT') throw new Error('tab.select() requires a <select> element');
          const wanted = new Set(vals); const selected = [];
          for (let i = 0; i < this.options.length; i++) { const o = this.options[i]; o.selected = wanted.has(o.value); if (o.selected) selected.push(o.value); }
          this.dispatchEvent(new Event('input', { bubbles: true })); this.dispatchEvent(new Event('change', { bubbles: true }));
          return selected; }"#, vec![json!(values)]).await
    }

    /// `tab.id(n)`: 관찰 번호의 요소가 아직 문서에 붙어 있는지 보고 객체를 돌려준다.
    pub async fn id_object(&mut self, id: u64) -> R<String> {
        let Some(&backend) = self.elements.get(&id) else { return Err(format!("Unknown element id {id}. Run tab.observe() to refresh the element list.")) };
        let stale = format!("Element id {id} is stale. Run tab.observe() again.");
        let resolved = self.cmd("DOM.resolveNode", json!({"backendNodeId": backend})).await;
        let Some(obj) = resolved.ok().and_then(|v| v["object"]["objectId"].as_str().map(str::to_string)) else {
            self.clear_elements();
            return Err(stale);
        };
        match self.call_on(&obj, "function(){ return this.isConnected; }", vec![]).await {
            Ok(Value::Bool(true)) => Ok(obj),
            _ => {
                self.clear_elements();
                Err(stale)
            }
        }
    }

    pub async fn observe(&mut self, viewport_only: bool, include_all: bool) -> R<Value> {
        self.clear_elements();
        let r = self.cmd("Accessibility.getFullAXTree", json!({})).await?;
        let nodes = r["nodes"].as_array().cloned().unwrap_or_default();
        let entries = Tree::build(&nodes).entries(include_all).ok_or("Accessibility snapshot unavailable")?;
        let mut out = Vec::new();
        for (backend, node) in entries {
            if !(include_all || ax::is_interactive(&node)) {
                continue;
            }
            // `node.elementHandle()`: DOM 노드로 풀리지 않으면 건너뛴다.
            let Some(obj) = self.cmd("DOM.resolveNode", json!({"backendNodeId": backend})).await.ok().and_then(|v| v["object"]["objectId"].as_str().map(str::to_string)) else { continue };
            if viewport_only {
                let inside = self.call_on(&obj, "function(){ return new Promise(res => { const o = new IntersectionObserver(es => { o.disconnect(); res(es[0].intersectionRatio); }); o.observe(this); }); }", vec![]).await.ok().and_then(|v| v.as_f64()).unwrap_or(0.0);
                if inside <= 0.0 {
                    continue;
                }
            }
            self.counter += 1;
            let id = self.counter;
            self.elements.insert(id, backend);
            let mut e = serde_json::Map::new();
            e.insert("id".into(), json!(id));
            for key in ["role", "name", "value", "description", "keyshortcuts"] {
                if let Some(v) = node.get(key) {
                    e.insert(key.into(), v.clone());
                }
            }
            e.insert("states".into(), json!(ax::states(&node)));
            out.push(Value::Object(e));
        }
        let scroll = self.eval("({x: scrollX, y: scrollY, width: innerWidth, height: innerHeight, scrollWidth: document.documentElement.scrollWidth, scrollHeight: document.documentElement.scrollHeight})").await?;
        self.refresh_info().await;
        Ok(json!({"url": self.url, "title": self.title, "viewport": self.viewport, "scroll": scroll, "elements": out}))
    }
}

