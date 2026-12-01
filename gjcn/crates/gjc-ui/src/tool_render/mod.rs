//! 도구 호출·결과 렌더러(원본 `tools/*.ts`의 renderCall/renderResult, `tools/render-utils.ts`, `tui/*.ts`).

pub mod ask;
pub mod bash;
pub mod bm25;
pub mod diff;
pub mod edit;
pub mod find;
pub mod goal;
pub mod grouped_file_tree;
pub mod json_tree;
pub mod lang_from_path;
pub mod move_session;
pub mod read;
pub mod render_utils;
pub mod resolve;
pub mod search;
pub mod todo;
pub mod tui_blocks;
pub mod web_search;
pub mod write;

use std::rc::Rc;

use gjc_core::message::UserContentBlock;
use gjc_tui::component::Component;
use serde_json::Value;

use crate::theme::Theme;

/// 원본 `RenderResultOptions & { renderContext? }`. `home`은 `os.homedir()` 대용(경로 줄임용).
#[derive(Clone, Debug, Default)]
pub struct RenderOptions {
    pub expanded: bool,
    pub is_partial: bool,
    pub spinner_frame: Option<usize>,
    pub render_context: Option<Value>,
    pub home: Option<String>,
    /// 프로젝트 디렉터리(원본 `getProjectDir()`). 작업 디렉터리 표시를 줄일 때 쓴다.
    pub project_dir: Option<String>,
    /// `app.tools.expand`의 첫 키 이름(원본 `getKeybindings().getKeys(...)[0]`). 없으면 "expand tools".
    pub expand_key: Option<String>,
}

/// 원본 렌더러에 넘기는 결과(`{content, details, isError}`).
#[derive(Clone, Debug, Default)]
pub struct ToolResultView {
    pub content: Vec<UserContentBlock>,
    pub details: Option<Value>,
    pub is_error: bool,
}

impl ToolResultView {
    /// 원본 `content.filter(type === "text")`의 본문들.
    pub fn text_parts(&self) -> Vec<&str> {
        self.content.iter().filter_map(|b| if let UserContentBlock::Text(t) = b { Some(t.text.as_str()) } else { None }).collect()
    }
    /// 원본 `content.find(c => c.type === "text")?.text`.
    pub fn first_text(&self) -> Option<&str> {
        self.text_parts().into_iter().next()
    }
}

/// 원본 `ToolRenderer`.
pub trait ToolRenderer {
    fn render_call(&self, args: &Value, options: &RenderOptions, theme: &Rc<Theme>) -> Box<dyn Component>;
    fn render_result(&self, result: &ToolResultView, options: &RenderOptions, theme: &Rc<Theme>, args: Option<&Value>) -> Box<dyn Component>;
    fn merge_call_and_result(&self) -> bool {
        false
    }
    /// 배경 상자 없이 응답 흐름 안에 그린다.
    fn inline(&self) -> bool {
        false
    }
}

/// 렌더 클로저를 그대로 컴포넌트로 만든다(원본의 `{ render(width), invalidate() {} }` 객체 리터럴).
/// 클로저는 만들 때 붙잡은 값과 폭만으로 줄이 정해지므로(상태가 바뀌면 호출자가 컴포넌트를 새로 만든다) 같은 폭의 결과를 기억해 둔다.
/// 원본은 `CachedOutputBlock`·`Text`의 캐시가 같은 일을 한다. 코드 강조·줄 접기를 프레임마다 다시 하면 긴 대화에서 키 하나마다 수백 ms가 든다.
pub struct FnComponent<F: FnMut(usize) -> Vec<String>> {
    render: F,
    memo: Option<(usize, Vec<String>)>,
}

#[allow(non_snake_case)]
pub fn FnComponent<F: FnMut(usize) -> Vec<String>>(render: F) -> FnComponent<F> {
    FnComponent { render, memo: None }
}

impl<F: FnMut(usize) -> Vec<String>> Component for FnComponent<F> {
    fn render(&mut self, width: usize) -> Vec<String> {
        if let Some((w, lines)) = &self.memo
            && *w == width
        {
            return lines.clone();
        }
        let lines = (self.render)(width);
        self.memo = Some((width, lines.clone()));
        lines
    }
    fn invalidate(&mut self) {
        self.memo = None;
    }
}

/// JS 참/거짓(`!!value`)과 같은 판정.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// JS 템플릿 리터럴 보간(`${v}`)과 같은 문자열화(배열·객체는 근사하지 않고 흔한 형태만).
pub fn js_to_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), crate::js::js_num_to_string),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { js_to_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// 원본 `renderItem`이 문자열을 돌려줄 때: 빈 문자열은 줄 없음(`rendered ? [rendered] : []`).
pub fn one(s: String) -> Vec<String> {
    if s.is_empty() { Vec::new() } else { vec![s] }
}

/// 원본 `args.x` 가 문자열일 때만 꺼낸다.
pub fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// 원본 `toolRenderers[name]`(tools/renderers.ts). 이식한 도구만 돌려준다.
pub fn tool_renderer(name: &str) -> Option<Box<dyn ToolRenderer>> {
    Some(match name {
        "bash" => Box::new(bash::BashRenderer),
        "edit" | "apply_patch" => Box::new(edit::EditRenderer),
        "read" => Box::new(read::ReadRenderer),
        "ask" => Box::new(ask::AskRenderer),
        "find" => Box::new(find::FindRenderer),
        "goal" => Box::new(goal::GoalRenderer),
        "todo_write" => Box::new(todo::TodoWriteRenderer),
        "write" => Box::new(write::WriteRenderer),
        "search" => Box::new(search::SearchRenderer),
        "move_session" => Box::new(move_session::MoveSessionRenderer),
        "resolve" => Box::new(resolve::ResolveRenderer),
        "search_tool_bm25" => Box::new(bm25::SearchToolBm25Renderer),
        "web_search" => Box::new(web_search::WebSearchRenderer),
        _ => return None,
    })
}
