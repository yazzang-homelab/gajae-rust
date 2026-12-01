//! 탭 하나(CDP 대상 세션)에 대한 동작: 이동·요소 찾기·클릭·입력·관찰. 원본 `tab-worker.ts`의 `TabApi`(`#createTabApi`, 718-790)에 해당한다.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::cdp::{Cdp, Event};

pub type R<T> = Result<T, String>;

pub struct Tab {
    pub cdp: Arc<Cdp>,
    pub target_id: String,
    pub session: String,
    pub url: String,
    pub title: String,
    pub viewport: Value,
    pub dialogs: Option<String>,
    /// 관찰 번호 → DOM 노드 번호(원본 `#elementCache`).
    pub(super) elements: HashMap<u64, i64>,
    pub(super) counter: u64,
    /// 마지막 마우스 위치(휠 입력이 이 자리로 간다. puppeteer 기본은 0,0).
    pub(super) mouse: (f64, f64),
    pub timeout: Duration,
}

/// 요소를 찾는 JS(원본 `normalizeSelector` 규칙에 맞춘 CSS·`text/`·`xpath/`).
const FIND_JS: &str = r#"(function(sel){
  const q = (s) => { try { return document.querySelector(s); } catch (e) { throw new Error('Failed to execute querySelector: ' + e.message); } };
  if (sel.startsWith('text/')) {
    const text = sel.slice(5); let best = null;
    const walk = (root) => { for (const el of root.querySelectorAll('*')) {
      if (el.children.length === 0 || ![...el.children].some(c => (c.textContent||'').includes(text))) { if ((el.textContent||'').includes(text) && !['SCRIPT','STYLE','HEAD','TITLE','META','HTML'].includes(el.tagName)) { if (!best) best = el; } } } };
    walk(document); return best;
  }
  if (sel.startsWith('xpath/')) return document.evaluate(sel.slice(6), document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue;
  return q(sel);
})"#;

impl Tab {
    pub fn new(cdp: Arc<Cdp>, target_id: String, session: String, viewport: Value, timeout: Duration) -> Self {
        Self { cdp, target_id, session, url: String::new(), title: String::new(), viewport, dialogs: None, elements: HashMap::new(), counter: 0, mouse: (0.0, 0.0), timeout }
    }

    pub async fn cmd(&self, method: &str, params: Value) -> R<Value> {
        self.cdp.send(method, params, Some(&self.session)).await
    }

    pub async fn eval(&self, expr: &str) -> R<Value> {
        let r = self.cmd("Runtime.evaluate", json!({"expression": expr, "returnByValue": true, "awaitPromise": true})).await?;
        if let Some(ex) = r.get("exceptionDetails") {
            let msg = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("evaluation failed");
            return Err(msg.lines().next().unwrap_or(msg).to_string());
        }
        Ok(r["result"]["value"].clone())
    }

    /// 주소·제목 갱신(원본 `#postReadyInfo`).
    pub async fn refresh_info(&mut self) {
        // puppeteer `page.url()`는 주 프레임의 주소(+ 조각)다.
        if let Ok(v) = self.cmd("Page.getFrameTree", json!({})).await {
            let f = &v["frameTree"]["frame"];
            self.url = format!("{}{}", f["url"].as_str().unwrap_or(""), f["urlFragment"].as_str().unwrap_or(""));
        }
        self.title = self.eval("document.title").await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    }

    pub(super) fn clear_elements(&mut self) {
        self.elements.clear();
        self.counter = 0;
    }

    /// `page.goto`: 새 문서가 `wait_until` 시점에 이를 때까지 기다린다. 오류 글자는 puppeteer와 같다(`<errorText> at <url>`).
    pub async fn goto(&mut self, url: &str, wait_until: &str) -> R<()> {
        self.clear_elements();
        let mut rx = self.cdp.subscribe();
        let r = self.cmd("Page.navigate", json!({"url": url})).await?;
        // puppeteer는 HTTP 상태 오류(`ERR_HTTP_RESPONSE_CODE_FAILURE`)를 이동 실패로 보지 않는다.
        if let Some(err) = r["errorText"].as_str().filter(|e| *e != "net::ERR_HTTP_RESPONSE_CODE_FAILURE") {
            return Err(format!("{err} at {url}"));
        }
        let Some(loader) = r["loaderId"].as_str().map(str::to_string) else {
            return Ok(()); // 같은 문서 안 이동
        };
        let want = match wait_until {
            "domcontentloaded" => "DOMContentLoaded",
            "networkidle0" => "networkIdle",
            "networkidle2" => "networkAlmostIdle",
            _ => "load",
        };
        self.wait_lifecycle(&mut rx, &loader, want).await
    }

    async fn wait_lifecycle(&self, rx: &mut broadcast::Receiver<Event>, loader: &str, want: &str) -> R<()> {
        // 이벤트가 구독 전에 지나갔을 수 있으니 준비 상태도 함께 본다.
        let deadline = Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("Navigation timeout of {} ms exceeded", self.timeout.as_millis()));
            }
            match tokio::time::timeout(left.min(Duration::from_millis(200)), rx.recv()).await {
                Ok(Ok(e)) => {
                    if e.session_id.as_deref() == Some(&self.session) && e.method == "Page.lifecycleEvent" && e.params["loaderId"] == loader && e.params["name"] == want {
                        return Ok(());
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(_)) => return Err("Connection closed.".into()),
                Err(_) => {
                    let ready = self.eval("document.readyState").await.ok();
                    let done = match want {
                        "DOMContentLoaded" => matches!(ready.as_ref().and_then(Value::as_str), Some("interactive" | "complete")),
                        "load" => ready.as_ref().and_then(Value::as_str) == Some("complete"),
                        _ => false,
                    };
                    if done {
                        return Ok(());
                    }
                }
            }
        }
    }

    pub async fn back(&mut self) -> R<()> {
        let h = self.cmd("Page.getNavigationHistory", json!({})).await?;
        let idx = h["currentIndex"].as_i64().unwrap_or(0);
        if idx <= 0 {
            return Ok(());
        }
        let entry = &h["entries"][(idx - 1) as usize];
        let (id, want_url) = (entry["id"].as_i64().unwrap_or(0), entry["url"].as_str().unwrap_or("").to_string());
        self.cmd("Page.navigateToHistoryEntry", json!({"entryId": id})).await?;
        // 뒤로 가기는 bfcache에서 되살리면 load 이벤트가 없다. 주소가 바뀌고 문서가 다 올라올 때까지 본다.
        let deadline = Instant::now() + self.timeout;
        while Instant::now() < deadline {
            let url = self.cmd("Page.getFrameTree", json!({})).await.ok().map(|v| format!("{}{}", v["frameTree"]["frame"]["url"].as_str().unwrap_or(""), v["frameTree"]["frame"]["urlFragment"].as_str().unwrap_or("")));
            if url.as_deref() == Some(&want_url) && self.eval("document.readyState").await.ok().as_ref().and_then(Value::as_str) == Some("complete") {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(format!("Navigation timeout of {} ms exceeded", self.timeout.as_millis()))
    }

    /// 선택자로 요소를 기다려 객체 id를 돌려준다(`page.locator(...).waitHandle()`).
    pub async fn wait_for(&self, selector: &str) -> R<String> {
        let sel = normalize_selector(selector)?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let r = self.cmd("Runtime.evaluate", json!({"expression": format!("({FIND_JS})({})", json!(sel)), "returnByValue": false})).await?;
            if let Some(ex) = r.get("exceptionDetails") {
                return Err(ex["exception"]["description"].as_str().unwrap_or("selector error").lines().next().unwrap_or("").to_string());
            }
            if r["result"]["subtype"] == "node" {
                return Ok(r["result"]["objectId"].as_str().unwrap_or("").to_string());
            }
            if Instant::now() >= deadline {
                return Err(format!("Waiting for selector `{sel}` failed"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub(super) async fn call_on(&self, object_id: &str, func: &str, args: Vec<Value>) -> R<Value> {
        let args: Vec<Value> = args.into_iter().map(|v| json!({"value": v})).collect();
        let r = self.cmd("Runtime.callFunctionOn", json!({"objectId": object_id, "functionDeclaration": func, "arguments": args, "returnByValue": true, "awaitPromise": true})).await?;
        if let Some(ex) = r.get("exceptionDetails") {
            return Err(ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("call failed").lines().next().unwrap_or("").to_string());
        }
        Ok(r["result"]["value"].clone())
    }

    /// 보이는 곳으로 스크롤하고 가운데 점을 돌려준다(puppeteer `clickablePoint`).
    async fn clickable_point(&self, object_id: &str) -> R<(f64, f64)> {
        self.call_on(object_id, "function(){ this.scrollIntoView({block:'center',inline:'center',behavior:'instant'}); }", vec![]).await.ok();
        let v = self.call_on(object_id, "function(){ const r = this.getBoundingClientRect(); const l=Math.max(0,r.left), t=Math.max(0,r.top), rr=Math.min(innerWidth,r.right), b=Math.min(innerHeight,r.bottom); return [(l+rr)/2,(t+b)/2,r.width,r.height]; }", vec![]).await?;
        let a = v.as_array().ok_or("Node is either not clickable or not an Element")?;
        if a[2].as_f64().unwrap_or(0.0) < 1.0 || a[3].as_f64().unwrap_or(0.0) < 1.0 {
            return Err("Node is either not clickable or not an Element".into());
        }
        Ok((a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0)))
    }

    async fn mouse_click(&mut self, x: f64, y: f64) -> R<()> {
        self.cmd("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y})).await?;
        self.cmd("Input.dispatchMouseEvent", json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1})).await?;
        self.cmd("Input.dispatchMouseEvent", json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1})).await?;
        self.mouse = (x, y);
        Ok(())
    }

    pub async fn click_object(&mut self, object_id: &str) -> R<()> {
        let (x, y) = self.clickable_point(object_id).await?;
        self.mouse_click(x, y).await
    }

    /// `tab.click(selector)`. `text/`는 원본 `clickQueryHandlerText`(가장 위쪽 후보·실행 가능성 검사·100ms 재시도)를 따른다.
    pub async fn click(&mut self, selector: &str) -> R<()> {
        let sel = normalize_selector(selector)?;
        if sel.starts_with("text/") {
            return self.click_text(&sel).await;
        }
        let obj = self.wait_for(&sel).await?;
        self.click_object(&obj).await
    }

    async fn click_text(&mut self, sel: &str) -> R<()> {
        let deadline = Instant::now() + self.timeout;
        let (mut seen, mut reason) = (0, "unknown".to_string());
        while Instant::now() < deadline {
            let js = format!("({CLICK_TEXT_JS})({})", json!(sel[5..]));
            let v = self.eval(&js).await?;
            seen = v["seen"].as_u64().unwrap_or(0);
            if v["ok"] == true {
                let (x, y) = (v["x"].as_f64().unwrap_or(0.0), v["y"].as_f64().unwrap_or(0.0));
                return self.mouse_click(x, y).await;
            }
            reason = v["reason"].as_str().unwrap_or("unknown").to_string();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(format!("Timed out clicking {sel} (seen {seen} matches; last reason: {reason}). If there are multiple matching elements, use observe + tab.id() or a more specific selector."))
    }
}

pub fn normalize_selector(selector: &str) -> R<String> {
    if selector.trim().is_empty() {
        return Err("Selector must be a non-empty string (CSS or a Puppeteer query handler). For numeric observation ids, use (await tab.id(id)).click() instead of tab.click(id).".into());
    }
    Ok(match () {
        _ if selector.starts_with("p-text/") => format!("text/{}", &selector[7..]),
        _ if selector.starts_with("p-xpath/") => format!("xpath/{}", &selector[8..]),
        _ if selector.starts_with("p-pierce/") => format!("pierce/{}", &selector[9..]),
        _ if selector.starts_with("p-aria/") => format!("aria/{}", &selector[7..]),
        _ if selector.starts_with("p-") => return Err(format!("Unsupported selector prefix. Use CSS or puppeteer query handlers (aria/, text/, xpath/, pierce/). Got: {selector}")),
        _ => selector.to_string(),
    })
}

/// `text/` 선택자 클릭 대상 계산(원본 `resolveActionableQueryHandlerClickTarget`·`isClickActionable`의 JS 이식).
const CLICK_TEXT_JS: &str = r#"(function(text){
  const out = [];
  for (const el of document.querySelectorAll('*')) {
    if (['SCRIPT','STYLE','HEAD','TITLE','META','HTML'].includes(el.tagName)) continue;
    if (![...el.children].some(c => (c.textContent||'').includes(text)) && (el.textContent||'').includes(text)) out.push(el);
  }
  const cands = [];
  for (const h of out) {
    const t = h.closest('a,button,[role="button"],[role="link"],input[type="button"],input[type="submit"]') || h;
    const r = t.getBoundingClientRect();
    const inView = r.bottom > 0 && r.right > 0 && r.top < innerHeight && r.left < innerWidth;
    if (!inView || r.width < 1 || r.height < 1) continue;
    cands.push({t, r});
  }
  if (!cands.length) return {ok:false, seen: out.length, reason: out.length ? 'no-visible-candidate' : 'no-matches'};
  cands.sort((a,b) => a.r.y - b.r.y || a.r.x - b.r.x);
  const el = cands[0].t; const s = getComputedStyle(el);
  const bad = (reason) => ({ok:false, seen: out.length, reason});
  if (s.display === 'none') return bad('display:none');
  if (s.visibility === 'hidden') return bad('visibility:hidden');
  if (s.pointerEvents === 'none') return bad('pointer-events:none');
  if (Number(s.opacity) === 0) return bad('opacity:0');
  const r = el.getBoundingClientRect();
  const l = Math.max(0, Math.min(innerWidth, r.left)), rt = Math.max(0, Math.min(innerWidth, r.right));
  const tp = Math.max(0, Math.min(innerHeight, r.top)), bt = Math.max(0, Math.min(innerHeight, r.bottom));
  if (rt - l < 1 || bt - tp < 1) return bad('off-viewport');
  const x = Math.floor((l + rt) / 2), y = Math.floor((tp + bt) / 2);
  const top = document.elementFromPoint(x, y);
  if (!top) return bad('elementFromPoint-null');
  if (top === el || el.contains(top) || top.contains(el)) return {ok:true, seen: out.length, x, y};
  return bad('obscured');
})"#;
