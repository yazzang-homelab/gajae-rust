//! 원본 markit 변환기(`vendor/markit-ai/dist/converters/{ipynb,xlsx,pptx}.js`)의 이식.
//! 원본은 jszip + fast-xml-parser. 여기서는 `read_archive_zip`의 zip 읽기와 아래의 최소 XML 트리를 쓴다.
//! 미구현: docx(mammoth)·epub·pdf·rtf — `convert_bytes`가 "Unsupported format" 오류를 돌려준다.

use super::read_archive_zip::read_entries;
use super::read_html::decode_entities;

/// 최소 XML 요소(fast-xml-parser의 `ignoreAttributes:false` 모양에 대응).
#[derive(Debug, Default, Clone)]
struct Xml {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Xml>,
    text: String,
}

impl Xml {
    fn kids<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Xml> {
        self.children.iter().filter(move |c| c.name == name)
    }
    fn kid(&self, name: &str) -> Option<&Xml> {
        self.children.iter().find(|c| c.name == name)
    }
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    fn path(&self, names: &[&str]) -> Option<&Xml> {
        names.iter().try_fold(self, |n, k| n.kid(k))
    }
}

fn parse_xml(src: &str) -> Xml {
    let mut root = Xml::default();
    let mut stack: Vec<Xml> = Vec::new();
    let b = src.as_bytes();
    let (mut i, mut text_start) = (0, 0);
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        if let Some(top) = stack.last_mut() {
            top.text.push_str(&decode_entities(&src[text_start..i]));
        }
        let rest = &src[i..];
        if rest.starts_with("<![CDATA[") {
            let end = rest.find("]]>").unwrap_or(rest.len());
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&rest[9..end]);
            }
            i += (end + 3).min(rest.len());
        } else if rest.starts_with("<!--") {
            i += rest.find("-->").map_or(rest.len(), |e| e + 3);
        } else if rest.starts_with("<?") || rest.starts_with("<!") {
            i += rest.find('>').map_or(rest.len(), |e| e + 1);
        } else if rest.starts_with("</") {
            if let Some(done) = stack.pop() {
                match stack.last_mut() {
                    Some(p) => p.children.push(done),
                    None => root.children.push(done),
                }
            }
            i += rest.find('>').map_or(rest.len(), |e| e + 1);
        } else {
            let end = rest.find('>').unwrap_or(rest.len() - 1);
            let self_closing = rest[..end].ends_with('/');
            let inner = &rest[1..if self_closing { end - 1 } else { end }];
            let name_end = inner.find(|c: char| c.is_whitespace()).unwrap_or(inner.len());
            let mut el = Xml { name: inner[..name_end].to_string(), ..Xml::default() };
            let mut a = &inner[name_end..];
            while let Some(eq) = a.find('=') {
                let key = a[..eq].trim().to_string();
                let after = a[eq + 1..].trim_start();
                let Some(q) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
                let Some(close) = after[1..].find(q) else { break };
                el.attrs.push((key, decode_entities(&after[1..1 + close])));
                a = &after[close + 2..];
            }
            i += end + 1;
            if self_closing {
                match stack.last_mut() {
                    Some(p) => p.children.push(el),
                    None => root.children.push(el),
                }
            } else {
                stack.push(el);
            }
        }
        text_start = i;
    }
    root
}

fn entry_text(entries: &[super::read_archive::Entry], path: &str) -> Option<String> {
    entries.iter().rev().find(|e| e.path == path && !e.is_directory).and_then(|e| e.data.as_ref()).map(|d| String::from_utf8_lossy(d).into_owned())
}

fn md_table(rows: &[Vec<String>]) -> String {
    let header = &rows[0];
    let mut lines = vec![format!("| {} |", header.join(" | ")), format!("| {} |", header.iter().map(|_| "---").collect::<Vec<_>>().join(" | "))];
    for r in &rows[1..] {
        lines.push(format!("| {} |", r.join(" | ")));
    }
    lines.join("\n")
}

/// JS `String(number)`에 해당하는 셀 값 표기.
fn cell_number(v: &str) -> String {
    match v.trim().parse::<f64>() {
        Ok(f) if !v.trim().is_empty() && f.is_finite() => super::read_sqlite::js_number(f),
        _ => v.to_string(),
    }
}

fn rich_text(si: &Xml) -> String {
    if let Some(t) = si.kid("t") {
        return t.text.clone();
    }
    si.kids("r").map(|r| r.kid("t").map(|t| t.text.clone()).unwrap_or_default()).collect()
}

fn xlsx(bytes: &[u8]) -> Result<String, String> {
    let entries = read_entries(bytes).map_err(|e| e.to_string())?;
    let shared: Vec<String> = entry_text(&entries, "xl/sharedStrings.xml").map(|x| parse_xml(&x)).and_then(|d| d.kid("sst").map(|s| s.kids("si").map(rich_text).collect())).unwrap_or_default();
    let wb = entry_text(&entries, "xl/workbook.xml").ok_or("Invalid XLSX: missing workbook.xml")?;
    let wb = parse_xml(&wb);
    let rels = entry_text(&entries, "xl/_rels/workbook.xml.rels").map(|x| parse_xml(&x));
    let rel_map: Vec<(String, String)> = rels
        .as_ref()
        .and_then(|r| r.kid("Relationships"))
        .map(|r| r.kids("Relationship").map(|x| (x.attr("Id").unwrap_or("").to_string(), x.attr("Target").unwrap_or("").to_string())).collect())
        .unwrap_or_default();
    let mut sections: Vec<String> = Vec::new();
    for sheet in wb.path(&["workbook", "sheets"]).map(|s| s.kids("sheet").collect::<Vec<_>>()).unwrap_or_default() {
        let Some((_, target)) = rel_map.iter().find(|(id, _)| Some(id.as_str()) == sheet.attr("r:id")) else { continue };
        let sheet_path = target.strip_prefix('/').map_or_else(|| format!("xl/{target}"), str::to_string);
        let Some(xml) = entry_text(&entries, &sheet_path) else { continue };
        let doc = parse_xml(&xml);
        let rows: Vec<&Xml> = doc.path(&["worksheet", "sheetData"]).map(|d| d.kids("row").collect()).unwrap_or_default();
        if rows.is_empty() {
            continue;
        }
        let mut table: Vec<Vec<String>> = rows
            .iter()
            .map(|row| {
                row.kids("c")
                    .map(|c| match c.attr("t") {
                        Some("s") => c.kid("v").and_then(|v| v.text.trim().parse::<usize>().ok()).and_then(|i| shared.get(i).cloned()).unwrap_or_default(),
                        Some("inlineStr") => c.kid("is").map(rich_text).unwrap_or_default(),
                        Some("b") => if c.kid("v").is_some_and(|v| v.text == "1") { "TRUE".into() } else { "FALSE".into() },
                        _ => c.kid("v").map(|v| cell_number(&v.text)).unwrap_or_default(),
                    })
                    .collect()
            })
            .collect();
        let max = table.iter().map(Vec::len).max().unwrap_or(0);
        for r in &mut table {
            r.resize(max, String::new());
        }
        sections.push(format!("## {}", sheet.attr("name").unwrap_or("undefined")));
        sections.push(md_table(&table));
    }
    Ok(sections.join("\n\n"))
}

fn shape_text(shape: &Xml) -> String {
    let Some(body) = shape.kid("p:txBody") else { return String::new() };
    let lines: Vec<String> = body.kids("a:p").filter_map(|p| {
        let parts: Vec<String> = p.kids("a:r").filter_map(|r| r.kid("a:t").map(|t| t.text.clone())).collect();
        (!parts.is_empty()).then(|| parts.concat())
    }).collect();
    lines.join("\n").trim().to_string()
}

fn pptx_table(gf: &Xml) -> Option<String> {
    let tbl = gf.path(&["a:graphic", "a:graphicData", "a:tbl"])?;
    let rows: Vec<Vec<String>> = tbl
        .kids("a:tr")
        .map(|row| {
            row.kids("a:tc")
                .map(|cell| {
                    let Some(body) = cell.kid("a:txBody") else { return String::new() };
                    body.kids("a:p").flat_map(|p| p.kids("a:r").filter_map(|r| r.kid("a:t").map(|t| t.text.clone()))).collect::<Vec<_>>().join(" ")
                })
                .collect()
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    let width = rows[0].len();
    let rows: Vec<Vec<String>> = rows.into_iter().enumerate().map(|(i, mut r)| { if i > 0 { while r.len() < width { r.push(String::new()); } } r }).collect();
    Some(md_table(&rows))
}

fn pptx(bytes: &[u8]) -> Result<String, String> {
    let entries = read_entries(bytes).map_err(|e| e.to_string())?;
    let pres = entry_text(&entries, "ppt/presentation.xml").ok_or("Invalid PPTX: missing presentation.xml")?;
    let pres = parse_xml(&pres);
    let rels = entry_text(&entries, "ppt/_rels/presentation.xml.rels").map(|x| parse_xml(&x));
    let rel_map: Vec<(String, String)> = rels
        .as_ref()
        .and_then(|r| r.kid("Relationships"))
        .map(|r| r.kids("Relationship").map(|x| (x.attr("Id").unwrap_or("").to_string(), x.attr("Target").unwrap_or("").to_string())).collect())
        .unwrap_or_default();
    let mut slide_paths: Vec<String> = pres
        .path(&["p:presentation", "p:sldIdLst"])
        .map(|l| l.kids("p:sldId").filter_map(|s| rel_map.iter().find(|(id, _)| Some(id.as_str()) == s.attr("r:id")).map(|(_, t)| format!("ppt/{t}"))).collect())
        .unwrap_or_default();
    if slide_paths.is_empty() {
        let re = regex::Regex::new(r"^ppt/slides/slide(\d+)\.xml$").expect("정적 정규식");
        let mut found: Vec<(u64, String)> = entries.iter().filter_map(|e| re.captures(&e.path).map(|c| (c[1].parse().unwrap_or(0), e.path.clone()))).collect();
        found.sort_by_key(|f| f.0);
        slide_paths = found.into_iter().map(|f| f.1).collect();
    }
    let mut sections = Vec::new();
    let mut image_count = 0;
    for (i, path) in slide_paths.iter().enumerate() {
        let Some(xml) = entry_text(&entries, path) else { continue };
        let slide = parse_xml(&xml);
        let Some(tree) = slide.path(&["p:sld", "p:cSld", "p:spTree"]) else { continue };
        let slide_rels = entry_text(&entries, &format!("{}.rels", path.replace("slides/slide", "slides/_rels/slide"))).map(|x| parse_xml(&x));
        let slide_rel_map: Vec<(String, String)> = slide_rels
            .as_ref()
            .and_then(|r| r.kid("Relationships"))
            .map(|r| r.kids("Relationship").map(|x| (x.attr("Id").unwrap_or("").to_string(), x.attr("Target").unwrap_or("").to_string())).collect())
            .unwrap_or_default();
        let mut lines = vec![format!("<!-- Slide {} -->", i + 1)];
        let mut is_title = true;
        for shape in tree.kids("p:sp") {
            let text = shape_text(shape);
            if text.is_empty() {
                continue;
            }
            lines.push(if is_title { format!("# {text}") } else { text });
            is_title = false;
        }
        for pic in tree.kids("p:pic") {
            let embed = pic.path(&["p:blipFill", "a:blip"]).and_then(|b| b.attr("r:embed"));
            let Some(target) = embed.and_then(|e| slide_rel_map.iter().find(|(id, _)| id == e)).map(|(_, t)| t.clone()) else { continue };
            let normalized = if let Some(rest) = target.strip_prefix("../") { format!("ppt/{rest}") } else if let Some(rest) = target.strip_prefix('/') { rest.to_string() } else { format!("ppt/slides/{target}") };
            if !entries.iter().any(|e| e.path == normalized) {
                continue;
            }
            image_count += 1;
            let name = pic.path(&["p:nvPicPr", "p:cNvPr"]).and_then(|c| c.attr("name")).filter(|n| !n.is_empty()).map_or_else(|| format!("image_{image_count}"), str::to_string);
            lines.push(format!("<!-- image: {name} (slide {}) -->", i + 1));
        }
        for gf in tree.kids("p:graphicFrame") {
            if let Some(t) = pptx_table(gf) {
                lines.push(t);
            }
        }
        if let Some(note_xml) = entry_text(&entries, &path.replace("slides/slide", "notesSlides/notesSlide")) {
            let note = parse_xml(&note_xml);
            if let Some(nt) = note.path(&["p:notes", "p:cSld", "p:spTree"]) {
                let texts: Vec<String> = nt
                    .kids("p:sp")
                    .filter(|ns| ns.path(&["p:nvSpPr", "p:nvPr", "p:ph"]).and_then(|p| p.attr("type")) != Some("sldImg"))
                    .map(shape_text)
                    .filter(|t| !t.is_empty())
                    .collect();
                if !texts.is_empty() {
                    lines.push("\n### Notes:".into());
                    lines.push(texts.join("\n"));
                }
            }
        }
        sections.push(lines.join("\n"));
    }
    Ok(sections.join("\n\n").trim().to_string())
}

fn str_or_join(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::Array(a)) => a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string)).collect(),
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn ipynb(bytes: &[u8]) -> Result<String, String> {
    let nb: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let mut sections: Vec<String> = Vec::new();
    let lang = nb.pointer("/metadata/kernelspec/language").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).or_else(|| nb.pointer("/metadata/language_info/name").and_then(|v| v.as_str()).filter(|s| !s.is_empty())).unwrap_or("python");
    for cell in nb.get("cells").and_then(|c| c.as_array()).map(Vec::as_slice).unwrap_or_default() {
        let source = str_or_join(cell.get("source"));
        match cell.get("cell_type").and_then(|v| v.as_str()) {
            Some("markdown") => sections.push(source),
            Some("code") => {
                sections.push(format!("```{lang}\n{source}\n```"));
                let mut outputs: Vec<String> = Vec::new();
                for out in cell.get("outputs").and_then(|o| o.as_array()).map(Vec::as_slice).unwrap_or_default() {
                    match out.get("output_type").and_then(|v| v.as_str()) {
                        Some("stream") => {
                            let t = str_or_join(out.get("text"));
                            if !t.trim().is_empty() {
                                outputs.push(t.trim().to_string());
                            }
                        }
                        Some("execute_result" | "display_data") => {
                            let p = str_or_join(out.pointer("/data/text~1plain"));
                            if !p.trim().is_empty() {
                                outputs.push(p.trim().to_string());
                            }
                        }
                        Some("error") => {
                            let tb: Vec<&str> = out.get("traceback").and_then(|t| t.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
                            if !tb.join("\n").trim().is_empty() {
                                let s = |k: &str| out.get(k).map_or_else(|| "undefined".to_string(), |v| v.as_str().map_or_else(|| v.to_string(), str::to_string));
                                outputs.push(format!("Error: {}: {}", s("ename"), s("evalue")));
                            }
                        }
                        _ => {}
                    }
                }
                if !outputs.is_empty() {
                    sections.push(format!("```\n{}\n```", outputs.join("\n")));
                }
            }
            Some("raw") => sections.push(format!("```\n{source}\n```")),
            _ => {}
        }
    }
    Ok(sections.join("\n\n").trim().to_string())
}

/// 확장자(점 포함, 소문자)로 변환기를 골라 마크다운을 만든다. 오류 문구는 원본 변환기 오류를 따른다.
pub(super) fn convert_bytes(bytes: &[u8], ext: &str) -> Result<String, String> {
    match ext.to_ascii_lowercase().as_str() {
        ".ipynb" => ipynb(bytes),
        ".xlsx" => xlsx(bytes),
        ".pptx" => pptx(bytes),
        ".docx" | ".epub" | ".pdf" => Err(format!("conversion is not supported by this build ({ext})")),
        other => Err(format!("Error: Unsupported format: {other}")),
    }
}
