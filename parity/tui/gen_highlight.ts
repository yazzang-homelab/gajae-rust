// 원본 네이티브 문법 강조(`pi_natives` highlightCode·supportsLanguage·getSupportedLanguages)의 기대값을 뽑는다.
// 대조 시험: gjcn/crates/gjc-tui/tests/highlight_parity.rs
// 실행: bun /root/tmp/gjc-native/parity/tui/gen_highlight.ts   (애드온은 ~/.gjc/natives/0.20.0 것을 읽기만 한다)
import { readFileSync, writeFileSync } from "node:fs";

// gen_fixtures.ts를 가져오면 다른 구역이 모두 도는 부작용이 있어 출력 함수만 따로 둔다.
const OUT = "/root/tmp/gjc-native/parity/tui/fixtures";
function out(name: string, data: unknown): void {
	writeFileSync(`${OUT}/${name}.json`, JSON.stringify(data));
	console.log(`${name}: ${Array.isArray(data) ? data.length : "obj"}건`);
}

const natives = require(`${process.env.HOME}/.gjc/natives/0.20.0/pi_natives.linux-x64-baseline.node`);
const ROOT = "/root/tmp/gjc-native";

// 시험 팔레트: 11범주가 모두 서로 다른 색이다(inserted·deleted 포함).
export const PALETTE = {
	comment: "\x1b[38;2;106;115;125m", keyword: "\x1b[38;2;255;123;114m", function: "\x1b[38;2;210;168;255m",
	variable: "\x1b[38;2;255;166;87m", string: "\x1b[38;2;165;214;255m", number: "\x1b[38;2;121;192;255m",
	type: "\x1b[38;2;126;231;135m", operator: "\x1b[38;2;255;123;114m", punctuation: "\x1b[38;2;201;209;217m",
	inserted: "\x1b[38;2;63;185;80m", deleted: "\x1b[38;2;248;81;73m",
};
// 일부 범주 색이 빈 문자열인 팔레트(빈 색은 입히지 않는다) + inserted·deleted 없음.
export const SPARSE = { ...PALETTE, comment: "", variable: "", inserted: undefined, deleted: undefined };

const read = (p: string, a = 0, b = 60) => readFileSync(`${ROOT}/${p}`, "utf8").split("\n").slice(a, b).join("\n");

const SNIPPETS: Record<string, string> = {
	rust: 'use std::collections::HashMap;\n\n/// 문서 주석\n#[derive(Debug, Clone)]\npub struct Foo<T: Clone> { a: u32, b: Option<&\'static str>, c: Vec<T> }\n\nimpl<T: Clone> Foo<T> {\n    pub fn new(a: u32) -> Self { Self { a, b: None, c: vec![] } }\n    fn run(&self) -> Result<(), Box<dyn std::error::Error>> {\n        let s = r#"raw\nstring"#; let n = 0xFF_u8 as i64 + 1_000;\n        match self.b { Some(x) if x.len() > 3 => println!("{x}"), _ => {} }\n        /* block /* nested */ */\n        Ok(())\n    }\n}\n',
	typescript: 'import { a, b } from "./mod";\ninterface Foo<T> { readonly x: T; y?: number }\ntype U = "a" | "b";\nexport async function run<T>(arg: Foo<T>, ...rest: string[]): Promise<void> {\n\tconst re = /ab+c/gi; const t = `tpl ${arg.x} end`;\n\tfor (const [k, v] of Object.entries(arg)) { if (k === "z") continue; await fetch(`/u/${v}`); }\n\treturn void 0;\n}\nclass A extends B implements C { #p = 1; static s = 2; get v() { return this.#p; } }\n// 줄 주석\n',
	tsx: 'import React from "react";\nexport const C = ({ n }: { n: number }) => {\n  const [s, set] = React.useState<number>(0);\n  return <div className="x" onClick={() => set(s + 1)}>{n} — {s}</div>;\n};\n',
	javascript: 'const o = { a: 1, "b": [1, 2, 3], f() { return this; } };\nlet x = o?.a ?? 5;\nfunction* g() { yield* [1, 2]; }\nnew Promise(r => setTimeout(r, 10)).then(() => console.log("ok"));\n',
	python: 'import os, sys\nfrom typing import Optional\n\n@decorator(1)\nclass A(Base):\n    """docstring\n    multi"""\n    def f(self, x: int = 3, *a, **k) -> Optional[str]:\n        s = f"{x!r:>10}" + \'q\' + r"\\d+"\n        return [i ** 2 for i in range(10) if i % 2 == 0] or None\n\nasync def g():\n    async with a as b: await b  # 주석\nlambda x: x + 0b101 + 3.14e-2\n',
	bash: '#!/usr/bin/env bash\nset -euo pipefail\nNAME="${1:-world}"\nfor f in *.txt; do\n  if [[ -f "$f" && $(wc -l < "$f") -gt 3 ]]; then echo "hi $NAME" | grep -E \'^h.*\' >> out.log; fi\ndone\ncat <<EOF\nheredoc $NAME\nEOF\nfn() { local x=$(date +%s); echo "$((x + 1))"; }\n# comment\n',
	json: '{\n  "name": "x",\n  "n": [1, 2.5, -3e2, true, false, null],\n  "o": { "k": "v\\n\\"q\\"", "e": {} },\n  "arr": []\n}\n',
	diff: 'diff --git a/src/a.rs b/src/a.rs\nindex 83db48f..bf2a3c1 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,5 +1,6 @@ fn main\n context line\n-removed line\n+added line\n+another added\n context two\n\\ No newline at end of file\n',
	yaml: '# config\nname: test\nlist:\n  - a\n  - b: 1\n    c: "str"\nanchors: &a { x: 1 }\nref: *a\nmulti: |\n  line1\n  line2\nbool: true\nnull_v: ~\n',
	toml: '[package]\nname = "x"\nversion = "0.1.0"\n[dependencies]\nserde = { version = "1", features = ["derive"] }\narr = [1, 2, 3]\nd = 1979-05-27T07:32:00Z\n# c\n',
	markdown: '# Title\n\nSome *emph* and **strong** with `code` and [link](http://x.y).\n\n- item 1\n- item 2\n\n```rust\nfn x() {}\n```\n> quote\n',
	html: '<!DOCTYPE html>\n<html lang="ko">\n<head><style>body { color: #fff; margin: 0 auto; }</style></head>\n<body class="a b"><!-- c -->\n<script>const x = 1; function f() { return "s"; }</script>\n<p id=\'p\'>text &amp; more</p></body></html>\n',
	css: '@media (max-width: 600px) { .a > .b:hover::before { color: rgb(1, 2, 3); content: "x"; margin: 0 !important; } }\n:root { --v: 10px; }\n#id { background: url(x.png) no-repeat; }\n',
	scss: '$c: #333;\n@mixin m($a) { width: $a; }\n.a { @include m(10px); &:hover { color: darken($c, 10%); } // c\n}\n',
	sql: "-- comment\nSELECT a.id, COUNT(*) AS n FROM t a LEFT JOIN u ON a.id = u.tid WHERE a.x > 5 AND b LIKE 'x%' GROUP BY a.id ORDER BY n DESC LIMIT 10;\nCREATE TABLE z (id INT PRIMARY KEY, name VARCHAR(20) NOT NULL);\n",
	go: 'package main\n\nimport "fmt"\n\ntype S struct { A int `json:"a"` }\n\nfunc (s *S) F(x int) (int, error) {\n\tch := make(chan int, 1)\n\tgo func() { ch <- x }()\n\tdefer fmt.Println("d")\n\treturn <-ch, nil\n}\n// c\n',
	java: 'package a.b;\nimport java.util.*;\n@Override\npublic class A<T extends Number> extends B implements C {\n  private static final int X = 0x10;\n  public <R> R f(List<? super T> l, String s) throws Exception { return null; }\n  /** doc */ void g() { var s = """\n  text"""; }\n}\n',
	c: '#include <stdio.h>\n#define MAX(a,b) ((a)>(b)?(a):(b))\ntypedef struct { int x; char *s; } P;\nstatic int f(const P *p) {\n  /* c */ for (int i = 0; i < 10; i++) printf("%d\\n", p->x + i);\n  return sizeof(P) > 0 ? 1 : 0;\n}\n',
	cpp: '#include <vector>\ntemplate<class T> struct S { std::vector<T> v; auto f() const -> T { return v.front(); } };\nnamespace n { class A : public B { public: virtual ~A() = default; }; }\nint main() { auto s = R"x(raw\nstr)x"; std::cout << s << 42u << \'c\'; }\n// c\n',
	csharp: 'using System;\nnamespace N {\n  public class A<T> : B where T : class {\n    [Obsolete("x")] public async Task<int> F(string s = "d") { var v = $"{s}!"; await Task.Delay(1); return 0; }\n  }\n}\n',
	php: '<?php\nnamespace A;\nclass B extends C { public function f(int $x = 1): ?string { return "s $x" . \'q\'; } }\n$a = [1, 2, "k" => fn($y) => $y * 2];\n// c\n?>\n',
	ruby: 'require "json"\nclass A < B\n  attr_reader :x\n  def initialize(x = 1, *r, k: 2) = @x = x\n  def f; puts "a #{@x}"; [1, 2].map { |i| i * 2 }; end\nend\n# c\nh = { a: 1, "b" => :sym }\n',
	lua: '-- comment\nlocal t = { a = 1, [2] = "s" }\nfunction M.f(x, ...) if x then return #t + 1 elseif y then goto done end ::done:: end\nprint(("x"):rep(3), [[long\nstring]])\n',
	kotlin: 'package a\nimport b.C\ndata class P(val a: Int, var b: String? = null)\nfun main(args: Array<String>) { val x = listOf(1, 2).map { it * 2 }; println("x=$x") }\n',
	swift: 'import Foundation\nstruct P { var a: Int; let b: String? }\nfunc f(_ x: Int, y: String = "d") -> Int { guard x > 0 else { return 0 }; return x + 1 }\n// c\n',
	perl: 'use strict;\nmy %h = (a => 1);\nsub f { my ($x, @r) = @_; return $x =~ /^a(\\d+)/ ? "m$1" : \'n\'; }\nprint f("a1"), "\\n";\n# c\n',
	haskell: 'module M where\nimport Data.List (sort)\ndata T a = A a | B deriving (Show, Eq)\nf :: Int -> [Int] -> Int\nf x ys = x + sum [y * 2 | y <- ys, y > 0] -- c\n{- block -}\n',
	xml: '<?xml version="1.0"?>\n<root a="1"><!-- c --><item id=\'2\'>t &amp; u</item><![CDATA[x < y]]></root>\n',
	dockerfile: 'FROM node:20 AS build\nWORKDIR /app\nCOPY . .\nRUN npm ci && npm run build\nENV A=1\nCMD ["node", "dist/index.js"]\n# c\n',
	makefile: 'CC := gcc\n.PHONY: all\nall: main.o\n\t$(CC) -o $@ $^ # c\n%.o: %.c\n\t$(CC) -c $< -o $@\n',
	nix: '{ pkgs ? import <nixpkgs> {} }:\nlet x = 1; in pkgs.mkShell {\n  buildInputs = with pkgs; [ git "str" ./path ];\n  shellHook = \'\'\n    echo ${x}\n  \'\';\n} # c\n',
	julia: '# c\nmodule M\nusing LinearAlgebra\nstruct P{T<:Number} x::T end\nfunction f(x::Int; k=2)::Int\n    return x .+ k * 3.0e2 + 0x1F\nend\nprintln("s $(f(1))")\nend\n',
	mermaid: 'graph TD\n  A[Start] --> B{Is it?}\n  B -->|Yes| C[OK]\n  B -->|No| D[End]\n%% comment\n',
	astro: '---\nconst x = 1;\nimport A from "./A.astro";\n---\n<div class="a">{x}<A /></div>\n<style>.a { color: red; }</style>\n',
	ini: '; comment\n[section]\nkey = value\nn = 12\n',
	graphql: 'query Q($id: ID!) { user(id: $id) { name ...F } }\nfragment F on User { id }\n# c\n',
	proto: 'syntax = "proto3";\nmessage M { string a = 1; repeated int32 b = 2; map<string, M> m = 3; }\nservice S { rpc F (M) returns (M); }\n// c\n',
	terraform: 'resource "aws_x" "y" {\n  name = "a-${var.b}"\n  count = 2\n  tags = { k = "v" }\n}\n# c\n',
	r: 'f <- function(x, ...) { if (x > 1) x^2 else NA }\ndf <- data.frame(a = 1:3, b = c("x", "y"))\n# c\n',
	scala: 'package a\nobject O extends App { case class P(a: Int); def f[T](x: T): Option[T] = Some(x); val s = s"v=${1}" }\n',
	clojure: '(ns a.b (:require [c.d :as d]))\n(defn f [x & r] (let [y (inc x)] {:a y "b" [1 2]})) ; c\n',
	elixir: 'defmodule A do\n  def f(x, y \\\\ 1), do: x + y\n  @doc "d"\n  def g(%{a: a}), do: "s#{a}" |> String.upcase()\nend\n# c\n',
	erlang: '-module(a).\n-export([f/1]).\nf(X) when X > 1 -> {ok, X}; f(_) -> error. %% c\n',
	ocaml: 'let rec f x = match x with | 0 -> 1 | n -> n * f (n - 1)\ntype t = A | B of int (* c *)\n',
	vim: '" comment\nlet g:a = 1\nfunction! F(x)\n  return a:x + 1\nendfunction\nnnoremap <leader>f :call F(1)<CR>\n',
	powershell: '# c\nfunction F($a) { Get-ChildItem -Path "x" | Where-Object { $_.Length -gt 1 } }\n$h = @{ a = 1 }\n',
	cmake: 'cmake_minimum_required(VERSION 3.10)\nproject(x)\nadd_executable(x main.cpp)\n# c\n',
	gitignore: '# c\nnode_modules/\n*.log\n!keep.log\n',
	unknownlang: 'fn main() { let x = 1; // c\n"str" }\n',
	vue: '<template><div>{{ a }}</div></template>\n<script>export default { data() { return { a: 1 } } }</script>\n',
};

// 실제 파일 조각(원본·재구현 소스)
const REAL: Array<[string, string]> = [
	["rust", read("gjcn/crates/gjc-tui/src/utils.rs", 0, 80)],
	["rust", read("upstream/crates/pi-natives/src/highlight.rs", 0, 120)],
	["typescript", read("upstream/packages/tui/src/components/markdown.ts", 0, 120)],
	["python", read("parity/host_probe.py", 0, 90)],
	["bash", read("gjcn/env.sh", 0, 20) + "\n" + read("parity/tui/setup_ref.sh", 0, 30)],
	["json", read("upstream/packages/tui/package.json", 0, 60)],
	["toml", read("gjcn/Cargo.toml", 0, 60)],
	["markdown", read("upstream/packages/tui/README.md", 0, 80)],
	["diff", "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,3 +1,4 @@\n" + read("upstream/packages/tui/package.json", 0, 12).split("\n").map((l, i) => (i % 3 === 0 ? "+" : i % 3 === 1 ? "-" : " ") + l).join("\n")],
];

type Case = { lang: string | null; code: string; palette: "full" | "sparse"; want: string };
const cases: Case[] = [];
function add(lang: string | null, code: string, palette: "full" | "sparse" = "full") {
	const valid = lang && natives.supportsLanguage(lang) ? lang : undefined;
	cases.push({ lang, code, palette, want: natives.highlightCode(code, valid, palette === "full" ? PALETTE : SPARSE) });
}
for (const [lang, code] of Object.entries(SNIPPETS)) {
	add(lang, code);
	add(lang, code.replace(/\n$/, ""));
	if (["rust", "python", "json", "bash", "diff"].includes(lang)) add(lang, code, "sparse");
}
for (const [lang, code] of REAL) add(lang, code);
// 가장자리: 빈 입력·CRLF·탭·한글·미완성 구조·언어 표기 변형
for (const code of ["", "\n", "x", "한글 변수 = \"값\" // 주석\n", "a\r\nb\r\n", "\t\tx\t", "/* open", "\"unterminated", "<<EOF\nx"]) add("rust", code);
for (const lang of ["RUST", "Rs", "TS", "py", "sh", "zsh", "yml", "md", "c++", "hpp", "h", "mts", "jsx", "golang", "kt", "tf", "justfile", "patch", "docker", "mmd", "jl", "", "  ", "x".repeat(300)]) add(lang, SNIPPETS.rust.slice(0, 300));
add(null, SNIPPETS.rust);
out("highlight_cases", cases);

// 스트리밍: 코드를 일정 폭으로 늘리며(원본 체크포인트 캐시가 켜진 채로) 얻은 결과. 같은 입력의 콜드 결과와 같아야 한다.
const stream: Array<{ lang: string; palette: "full"; steps: Array<{ end: number; want: string }>; code: string }> = [];
for (const lang of ["rust", "python", "bash", "diff", "typescript", "json", "cpp"]) {
	const code = SNIPPETS[lang];
	const steps: Array<{ end: number; want: string }> = [];
	const ends = new Set<number>();
	for (let i = 1; i <= code.length; i += 7) ends.add(i);
	for (let i = 0; i < code.length; i++) if (code[i] === "\n") { ends.add(i); ends.add(i + 1); }
	ends.add(code.length);
	for (const end of [...ends].sort((a, b) => a - b)) steps.push({ end, want: natives.highlightCode(code.slice(0, end), natives.supportsLanguage(lang) ? lang : undefined, PALETTE) });
	stream.push({ lang, palette: "full", code, steps });
}
out("highlight_stream", stream);

// 언어 지원 판정과 문법 목록
const names = [...Object.keys(SNIPPETS), "RUST", "Rs", "ts", "tsx", "mjs", "cjs", "hh", "hxx", "csharp", "cs", "typescript", "text", "txt", "plain", "foo", "", "x".repeat(40), "sass", "less", "scss", "gql", "just", "makefile", "containerfile", "cfg", "conf", "properties", "gitattributes", "gitmodules", "svelte", "htm", "exs", "erl", "hs", "ml", "pl", "pm", "ps1", "rb", "rs", "sh", "tfvars", "lock", "zig", "dart", "d", "tex", "latex", "asm", "ada", "groovy", "objc", "objective-c", "matlab", "csv", "log", "jsonc", "json5", "svg", "rst", "rtf"];
out("highlight_support", { names: names.map(n => [n, natives.supportsLanguage(n)]), languages: natives.getSupportedLanguages() });
