## core_target_triage

gjc-bin is a program for Linux, built for x86_64 (64-bit).

- Evidence: `ev_5f0908ab34e9e63e428efa8247288e649a5a77cbb63115d9a157f52d440ed53d`
- Confidence: observed
- Limitations:
  - toolchain and packer hints come from markers that can be faked or borrowed

```json
{
  "architecture": "x86_64",
  "bits": 64,
  "dotnet_arch": null,
  "entry_point": "0x17bf400",
  "format": "elf",
  "format_name": "ELF (Linux, Android, BSD)",
  "kind": "executable",
  "libraries": [
    "libc.so.6",
    "ld-linux-x86-64.so.2",
    "libpthread.so.0",
    "libdl.so.2",
    "libm.so.6"
  ],
  "next_steps": [
    {
      "tool": "core_overview_show",
      "why": "a one-page summary: sections, imports, counts"
    },
    {
      "tool": "native_functions_list",
      "why": "every function we found"
    },
    {
      "tool": "native_strings_find",
      "why": "find text the program shows or uses"
    },
    {
      "tool": "native_function_study",
      "why": "a full dossier on one function (start with main or the entry point)"
    },
    {
      "tool": "core_feature_find",
      "why": "follow a word you see in the app to the code behind it"
    },
    {
      "tool": "native_layout_show",
      "why": "segments, symbols, relocations and hardening"
    }
  ],
  "operating_system": "Linux",
  "plain_english": "gjc-bin is a program for Linux, built for x86_64 (64-bit).",
  "recommended_toolsets": [
    "core",
    "native",
    "formats"
  ],
  "stripped": false,
  "symbol_table_stripped": false,
  "toolchain_hints": [
    {
      "category": "compiler",
      "evidence": ".comment: GCC: (Ubuntu 13.1.0-8ubuntu1~20.04.2) 13.1.0; rustc version 1.99.0-nightly (9f36de775 2026-07-19); Linker: LLD 22.1.8 (/checkout/src/llvm-project/llvm 52ed14fcd56afc30f9cccd8ca8ce237c2eef7e04); Ubuntu clang version 21.1.5 (++20251023083255+45afac62e373-1~exp1~20251023083404.50); Debian clang version 21.1.8 (++20251221033036+2078da43e25a-1~exp1~20251221153213.50)",
      "id": "compiler",
      "label": "Clang/LLVM",
      "strength": "strong"
    }
  ]
}
```

