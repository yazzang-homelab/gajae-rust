"""read 도구 코드 구조 요약 대조(원본 대 gjcn).

`tool_details.py`의 실행·대조 기계(모의 Anthropic 서버, 격리 HOME/에이전트 디렉터리, 세션 JSONL에서 도구 결과 추출)를 그대로 쓰고,
작업 폴더 파일과 호출 목록만 요약 사례로 바꾼다. 사용법은 `tool_details.py`와 같다:
  python3 parity/read_summary_probe.py <출력 폴더> <바이너리>
  python3 parity/read_summary_probe.py --compare <원본 폴더> <재구현 폴더>
"""
import os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
src = open(os.path.join(HERE, "tool_details.py"), encoding="utf-8").read()
# 끝의 인자 분기(`if sys.argv[1] == "--compare"` …)는 떼고 정의만 가져온다.
src = src[: src.index('if sys.argv[1] == "--compare":')]
G = {"__name__": "tool_details_core", "__file__": os.path.join(HERE, "tool_details.py")}
exec(compile(src, "tool_details.py", "exec"), G)

G["PORT"] = 18773
G["D"] = "/tmp/gjc-parity-read-summary"
G["WORK"] = G["D"] + "/work"

TS = '''import { a } from "./a";
import { b } from "./b";
import { c } from "./c";
import { d } from "./d";
import { e } from "./e";

/**
 * 긴 블록 주석.
 * 여러 줄이라 접힌다.
 * 셋째 줄.
 * 넷째 줄.
 * 다섯째 줄.
 */
export interface Options {
  name: string;
  size: number;
  flags: string[];
  nested: { x: number; y: number };
}

export enum Color {
  Red,
  Green,
  Blue,
  Alpha,
}

export class Greeter {
  private name: string = "world";
  constructor(name: string) {
    this.name = name;
    console.log(name);
    console.log(this.name);
  }
  greet(): string {
    const clean = this.name.trim();
    const label = clean || "world";
    return `hello ${label}`;
  }
  short(): number { return 1; }
}

export function outer(x: number): number {
  function inner(y: number): number {
    const z = y * 2;
    const w = z + 1;
    return w;
  }
  const table = {
    one: 1,
    two: 2,
    three: 3,
    four: 4,
  };
  return inner(x) + table.one;
}

export const handlers = [
  1,
  2,
  3,
  4,
];

const message = `
a
b
c
d
`;
'''
JS = '''const fs = require("fs");
const path = require("path");
const os = require("os");
const util = require("util");

function main(argv) {
  const out = [];
  for (const a of argv) {
    out.push(a);
  }
  return out;
}

module.exports = {
  main,
  other: function () {
    return 1;
  },
  list: [1, 2, 3, 4, 5],
};
'''
RS = '''use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::Path;

/// 문서 주석.
/// 둘째 줄.
pub struct Greeter {
    name: String,
    count: usize,
    items: Vec<String>,
    map: HashMap<String, String>,
}

pub enum Kind {
    A,
    B(u32),
    C { x: i32, y: i32 },
    D,
}

/* 블록 주석
 * 둘
 * 셋
 * 넷
 * 다섯
 * 여섯
 */
impl Greeter {
    pub fn new(name: &str) -> Self {
        let name = name.to_string();
        let count = 0;
        let items = Vec::new();
        let map = HashMap::new();
        Self { name, count, items, map }
    }

    fn greet(&self) -> String {
        match self.count {
            0 => "zero".to_string(),
            1 => "one".to_string(),
            _ => format!("many {}", self.name),
        }
    }

    fn tiny(&self) -> usize { 1 }
}

impl fmt::Display for Greeter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)?;
        write!(f, "{}", self.count)?;
        Ok(())
    }
}

macro_rules! twice {
    ($e:expr) => {
        {
            $e;
            $e
        }
    };
}

fn main() {
    let g = Greeter::new("x");
    println!("{}", g);
    let v = vec![
        1,
        2,
        3,
        4,
    ];
    println!("{:?}", v);
}
'''
PY = '''import os
import sys
import json
from typing import (
    Any,
    Dict,
    List,
)


class Greeter:
    """긴 독스트링.

    둘째 문단.
    셋째 줄.
    """

    def __init__(self, name):
        self.name = name
        self.count = 0
        self.items = []

    def greet(self, name: str) -> str:
        clean = name.strip()
        label = clean or "world"
        return f"hello {label}"

    @staticmethod
    def short(x):
        return x


CONFIG = {
    "a": 1,
    "b": 2,
    "c": 3,
    "d": 4,
}


def main():
    g = Greeter("x")
    for i in range(3):
        print(g.greet(str(i)))
    return CONFIG
'''
GO = '''package main

import (
	"fmt"
	"os"
	"strings"
)

type Greeter struct {
	Name  string
	Count int
	Items []string
	Flag  bool
}

func (g *Greeter) Greet() string {
	clean := strings.TrimSpace(g.Name)
	label := clean
	return fmt.Sprintf("hello %s", label)
}

func main() {
	g := &Greeter{Name: "x"}
	fmt.Println(g.Greet())
	os.Exit(0)
}
'''
JAVA = '''import java.util.List;
import java.util.Map;
import java.util.Set;
import java.io.File;

public class Greeter {
    private String name;
    private int count;

    public Greeter(String n) {
        this.name = n;
        this.count = 0;
        System.out.println(n);
    }

    public String greet() {
        String clean = name.trim();
        String label = clean;
        return "hello " + label;
    }
}
'''
C = '''#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>

struct greeter {
    int count;
    char *name;
    char *label;
    int flag;
};

enum color {
    RED,
    GREEN,
    BLUE,
    ALPHA,
};

int main(int argc, char **argv) {
    struct greeter g = {0, "x", "y", 1};
    printf("%d\\n", g.count);
    printf("%s\\n", g.name);
    return 0;
}
'''
CPP = '''#include <iostream>
#include <string>
#include <vector>

namespace app {
class Greeter {
public:
    Greeter(std::string n) : name(n) {}
    std::string greet() const {
        std::string label = name;
        label += "!";
        return label;
    }
private:
    std::string name;
};
}

int main() {
    app::Greeter g("x");
    std::cout << g.greet() << std::endl;
    return 0;
}
'''
CS = '''using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;

namespace App
{
    public class Greeter
    {
        private string name;

        public string Greet()
        {
            var clean = name.Trim();
            var label = clean;
            return "hello " + label;
        }
    }
}
'''
RB = '''require "json"

class Greeter
  def initialize(name)
    @name = name
    @count = 0
    @items = []
  end

  def greet
    clean = @name.strip
    label = clean
    "hello #{label}"
  end
end

CONFIG = {
  a: 1,
  b: 2,
  c: 3,
  d: 4,
}
'''
PHP = '''<?php
namespace App;

use Foo\\A;
use Foo\\B;
use Foo\\C;
use Foo\\D;

class Greeter {
    private $name;

    public function greet() {
        $clean = trim($this->name);
        $label = $clean;
        return "hello " . $label;
    }
}
'''
SH = '''#!/bin/bash
set -e

greet() {
  local name="$1"
  local label="$name"
  echo "hello $label"
}

if [ -n "$1" ]; then
  greet "$1"
  echo done
  echo ok
fi
'''
JSON_ = '{\n  "name": "x",\n  "items": [\n    1,\n    2,\n    3,\n    4\n  ],\n  "nested": {\n    "a": 1,\n    "b": 2,\n    "c": 3\n  }\n}\n'
CSS = 'body {\n  margin: 0;\n  padding: 0;\n  color: red;\n}\n\n@keyframes spin {\n  from { transform: rotate(0deg); }\n  to { transform: rotate(360deg); }\n}\n'
HTML = '<html>\n<head>\n<style>\nbody {\n  margin: 0;\n}\np {\n  color: red;\n}\n</style>\n<script>\nlet a = 1;\nlet b = 2;\nlet c = 3;\n</script>\n</head>\n<body>\n<div>\n<p>one</p>\n<p>two</p>\n<p>three</p>\n</div>\n</body>\n</html>\n'
YAML = 'a: 1\nb:\n  - 1\n  - 2\n  - 3\n  - 4\nc:\n  d: 1\n  e: 2\n  f: 3\n  g: 4\n'
TOML = '[a]\nx = 1\ny = 2\nz = 3\nw = 4\n\n[b]\nq = 1\n'
MD = '# 제목\n\n본문\n\n```ts\nconst a = 1;\nconst b = 2;\nconst c = 3;\n```\n\n- one\n- two\n- three\n- four\n'


def big_ts():
    parts = []
    for i in range(1, 1201):
        parts.append(f"export function handler{i}(request: Request, response: Response): Promise<void> {{\n  const a = {i};\n  const b = a + 1;\n  return Promise.resolve(b as unknown as void);\n}}\n")
    return "\n".join(parts)


def fixtures():
    w = lambda name, text: open(f"{G['WORK']}/{name}", "w", encoding="utf-8", newline="").write(text)
    for name, text in {"sample.ts": TS, "sample.tsx": TS.replace("export class", "export class"), "sample.js": JS, "sample.rs": RS, "sample.py": PY, "sample.go": GO, "sample.java": JAVA,
                       "sample.c": C, "sample.cpp": CPP, "sample.cs": CS, "sample.rb": RB, "sample.php": PHP, "sample.sh": SH, "sample.json": JSON_, "sample.css": CSS,
                       "sample.html": HTML, "sample.yaml": YAML, "sample.toml": TOML, "sample.md": MD, "notes.txt": MD, "sample.ps1": "function f {\n  1\n  2\n  3\n  4\n}\n",
                       "small.ts": "export function f() {\n  return 1;\n}\n", "small.rs": "fn main() {\n    let a = 1;\n    println!(\"{a}\");\n}\n",
                       "broken.ts": "export function broken( {\n  return 1;\n  return 2;\n  return 3;\n}\n", "crlf.ts": TS.replace("\n", "\r\n"),
                       "noeol.ts": "function f() {\n  const a = 1;\n  const b = 2;\n  return a + b;\n}", "empty.ts": "", "blank.ts": "\n\n\n",
                       "big.ts": big_ts(), "huge.ts": "".join(f"const v{i} = {i};\n" for i in range(1, 20102)) + "function f() {\n  1;\n  2;\n  3;\n  4;\n}\n",
                       "wide.ts": "export function wide() {\n  const s = '" + "w" * 2000 + "';\n  return s;\n  // c\n}\n",
                       "uni.ts": "export function 한글() {\n  const 이름 = '값';\n  return 이름;\n  // 끝\n}\n"}.items():
        w(name, text)
    os.makedirs(f"{G['WORK']}/sub", exist_ok=True)
    w("sub/nested.ts", TS)
    # RS_SETTINGS: 격리 에이전트 디렉터리의 config.yml로 쓸 설정(예: "read:\n  summarize:\n    enabled: false\n").
    if os.environ.get("RS_SETTINGS"):
        open(G["D"] + "/agent/config.yml", "w", encoding="utf-8").write(os.environ["RS_SETTINGS"])


G["fixtures"] = fixtures
R = lambda path, **kw: ("read", dict({"path": path}, **kw))
exts = ["ts", "tsx", "js", "rs", "py", "go", "java", "c", "cpp", "cs", "rb", "php", "sh", "json", "css", "html", "yaml", "toml", "md"]
CALLS = [R(f"sample.{e}") for e in exts] + [
    R("notes.txt"), R("sample.ps1"), R("small.ts"), R("small.rs"), R("broken.ts"), R("crlf.ts"), R("noeol.ts"), R("empty.ts"), R("blank.ts"), R("wide.ts"), R("uni.ts"), R("sub/nested.ts"),
    R("big.ts"), R("big.ts", truncation="head"), R("big.ts", truncation="last"), R("big.ts", truncation="both"), R("huge.ts"),
    R("sample.ts", truncation="head"), R("sample.ts", truncation="last"), R("sample.ts", truncation="both"),
    R("sample.ts:raw"), R("sample.ts:1-20"), R("sample.ts:30-"), R("sample.ts:5-7,40-45"), R("sample.rs:raw:1-5"), R("sample.py:20-25"), R("sample.md:raw"),
    R("sample.json:raw"),
]
G["CALLS"] = CALLS

if sys.argv[1] == "--compare":
    G["compare"](sys.argv[2], sys.argv[3])
else:
    G["run"](sys.argv[1], os.path.abspath(sys.argv[2]))
