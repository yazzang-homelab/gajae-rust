# gjc 0.20.0 ↔ oh-my-pi 계보 지도 (코드 줄 기준, `.ts/.tsx/.rs`)

생성: `python3 -B parity/omp_lineage.py upstream appclone/recon/omp-lineage.csv appclone/recon/omp-lineage.md fork=<v15.3.2 트리> a85=<a85bd522 트리> head=<최신 트리>`.

비교 지점:
- `fork`: oh-my-pi v15.3.2(7acc631, 2026-05-25) — gjc가 갈라진 지점(gjc ai·tui CHANGELOG의 마지막 상속 버전)
- `a85`: oh-my-pi a85bd522(18.3.1, 2026-09-25) — gjc가 Rust 크레이트를 다시 맞춘 고정점
- `head`: oh-my-pi 최신 — 재사용 후보가 지금도 살아 있는지

파일 판정: 상표 이름(oh-my-pi·omp·OMP_)을 gjc 이름으로 맞춘 뒤 비어 있지 않은 줄 다중집합으로 share=|gjc∩omp|/|gjc|, kept=|gjc∩omp|/|omp|. same(둘 다 ≥0.98)·omp-based(share ≥0.5)·omp-extended(kept ≥0.5: omp 파일을 거의 다 품고 gjc가 크게 키움)·mixed(share ≥0.15)·gjc-only. 귀속 지점은 fork·a85 중 겹친 줄이 많은 쪽. 'omp 줄'은 그 겹친 줄 수의 합이다.
한계: 줄 단위 근사다. 공통 관용구(`}`·import 줄)가 겹침을 약간 부풀리고, 파일을 쪼개거나 합친 경우는 짝을 못 찾아 gjc-only로 잡힌다.

전체 2169085줄 중 omp 줄 505068(23%; fork 귀속 327115·a85 귀속 177953). 소스만(src·crates) 1057072줄 중 370046(35%).
파일 판정별 줄: same 165858 · omp-based 326847 · omp-extended 230758 · mixed 102002 · gjc-only 1343620

|묶음|줄|omp 줄 비율|same|omp-based|omp-extended|mixed|gjc-only|
|---|---|---|---|---|---|---|---|
|packages/coding-agent/test|861688|9%|16944|48993|57595|26126|712030|
|packages/coding-agent/src/sdk|142685|0%|0|0|0|379|142306|
|packages/ai/test|114288|33%|9526|24701|19448|6895|53718|
|packages/coding-agent/src/session|91748|13%|75|2231|60502|0|28940|
|packages/coding-agent/src/modes|70911|32%|2321|15681|14166|10011|28732|
|crates/pi-natives|63934|42%|12027|16505|3452|207|31743|
|packages/coding-agent/src/tools|61231|45%|4025|25848|10839|0|20519|
|packages/coding-agent/src/gjc-runtime|56193|0%|0|0|0|0|56193|
|packages/ai/src/providers|53776|62%|1799|39965|7095|109|4808|
|packages/coding-agent/src/config|46339|18%|265|8529|11845|6876|18824|
|packages/tui/test|35329|22%|340|6984|4401|3539|20065|
|packages/agent/test|27774|17%|861|5778|0|356|20779|
|crates/pi-edit|27363|98%|25421|1942|0|0|0|
|packages/coding-agent/src/cli|27069|15%|230|3944|1169|2611|19115|
|packages/coding-agent/src/extensibility|24986|37%|1546|7209|3474|1776|10981|
|crates/brush-core-vendored|23258|97%|17814|5444|0|0|0|
|packages/coding-agent/src/web|21925|78%|10950|7119|1066|1196|1594|
|packages/ai/src/utils|18213|63%|4427|7775|1605|1156|3250|
|packages/coding-agent/src/coordinator-mcp|17790|0%|0|0|0|0|17790|
|crates/pi-shell|16808|79%|8218|4501|0|3905|184|
|packages/ai/src|16290|43%|88|4613|10297|751|541|
|packages/coding-agent/src/runtime-mcp|16183|10%|99|2183|0|0|13901|
|packages/coding-agent/bench|14667|1%|121|0|0|145|14401|
|packages/agent/src|14180|45%|1|4915|2525|5759|980|
|packages/coding-agent/scripts|13180|1%|86|48|69|0|12977|
|packages/coding-agent/src/task|13058|47%|1773|2111|3951|3060|2163|
|packages/natives/test|12967|6%|0|684|422|316|11545|
|packages/tui/src|12825|35%|77|4289|757|7174|528|
|packages/utils/test|11565|8%|382|350|322|1220|9291|
|packages/utils/src|9638|48%|1194|2919|0|3008|2517|
|crates/gjc-sdk|9568|0%|0|0|0|0|9568|
|crates/brush-builtins-vendored|8702|85%|6094|647|1718|0|243|
|packages/coding-agent/src/utils|8099|44%|302|3257|491|1023|3026|
|packages/tui/src/components|8005|50%|57|4187|103|2011|1647|
|crates/pi-walker|7299|90%|529|6770|0|0|0|
|packages/coding-agent/src/commands|6650|17%|193|320|292|3012|2833|
|packages/coding-agent/src/discovery|6242|55%|0|3341|2515|0|386|
|packages/coding-agent/src/lsp|6184|89%|1997|3960|29|0|198|
|packages/coding-agent/src/setup|6049|0%|0|0|0|0|6049|
|packages/coding-agent/src|5973|36%|79|1901|95|2875|1023|
|crates/pi-iso|5934|63%|1405|2537|0|0|1992|
|packages/typescript-edit-benchmark/src|5690|100%|5690|0|0|0|0|
|packages/coding-agent/src/slash-commands|5660|40%|481|760|2838|151|1430|
|packages/coding-agent/src/skill-state|5613|0%|0|0|0|0|5613|
|packages/coding-agent/src/harness-control-plane|5612|0%|0|0|0|0|5612|
|crates/pi-vfs|5532|99%|5082|450|0|0|0|
|packages/coding-agent/src/eval|5257|62%|293|2823|2047|20|74|
|packages/coding-agent/src/edit|5154|76%|326|4654|46|28|100|
|crates/pi-ast|4791|85%|1498|3293|0|0|0|
|packages/agent/src/compaction|4107|51%|28|3061|0|0|1018|
|packages/coding-agent/src/async|4022|0%|2|5|0|0|4015|
|packages/coding-agent/src/commit|3926|97%|2657|1253|16|0|0|
|packages/coding-agent/src/session-import|3830|1%|0|0|0|179|3651|
|packages/ai/src/provider-models|3800|73%|41|3537|0|222|0|
|packages/stats/src|3775|81%|700|2988|0|0|87|
|packages/agent/bench|3574|0%|0|0|0|0|3574|
|packages/coding-agent/src/vim|3436|100%|3436|0|0|0|0|
|packages/ai/src/auth-broker|3282|57%|5|1686|0|1544|47|
|packages/natives/native|3190|58%|0|2952|0|117|121|
|packages/coding-agent/src/internal-urls|2916|56%|692|822|227|888|287|
|packages/coding-agent/src/migrate|2856|2%|0|0|0|210|2646|
|packages/coding-agent/src/debug|2796|78%|1224|1249|0|0|323|
|packages/coding-agent/src/dap|2764|89%|527|2237|0|0|0|
|packages/stats/src/client|2678|96%|2001|677|0|0|0|
|packages/ai/src/usage|2646|81%|660|1358|0|395|233|
|packages/coding-agent/src/exec|2581|18%|152|47|0|870|1512|
|packages/coding-agent/src/crash|2412|0%|0|0|0|0|2412|
|packages/coding-agent/src/hooks|2410|0%|0|0|0|0|2410|
|packages/tui/bench|2398|72%|1737|0|0|0|661|
|packages/stats/test|2375|28%|261|451|0|298|1365|
|packages/coding-agent/src/hashline|2364|81%|1134|1026|204|0|0|
|packages/coding-agent/src/hindsight|2285|84%|191|2094|0|0|0|
|packages/coding-agent/src/capability|2154|61%|326|667|1161|0|0|
|packages/coding-agent/src/runtime|2051|0%|0|0|0|0|2051|
|packages/natives/bench|2045|9%|0|208|0|205|1632|
|packages/coding-agent/examples|1943|99%|1887|43|0|0|13|
|packages/coding-agent/src/memories|1840|86%|548|1292|0|0|0|
|packages/coding-agent/src/customization|1809|1%|0|0|0|131|1678|
|packages/coding-agent/src/autoresearch|1771|24%|0|737|0|0|1034|
|packages/ai/src/auth-gateway|1715|52%|3|329|1383|0|0|
|packages/orchestration-token-benchmark/src|1635|0%|0|0|0|0|1635|
|packages/coding-agent/src/defaults|1515|3%|0|0|0|317|1198|
|packages/natives/scripts|1463|26%|0|0|977|0|486|
|packages/coding-agent/src/telemetry|1315|0%|0|0|0|0|1315|
|packages/ai/scripts|1265|27%|0|0|926|0|339|
|packages/orchestration-token-benchmark/test|1196|0%|0|0|0|0|1196|
|packages/tui/src/chat|1177|0%|0|0|0|0|1177|
|packages/coding-agent/src/exa|1153|91%|672|481|0|0|0|
|packages/coding-agent/src/export|1059|59%|76|604|0|357|22|
|packages/coding-agent/src/progress|1054|0%|0|0|0|0|1054|
|crates/pi-diff|925|100%|925|0|0|0|0|
|packages/coding-agent/src/tui|900|77%|232|506|162|0|0|
|packages/coding-agent/src/ssh|864|96%|593|271|0|0|0|
|packages/coding-agent/src/goals|787|63%|3|639|75|0|70|
|packages/coding-agent/src/stt|668|91%|222|446|0|0|0|
|packages/ai/src/adapter-internals|664|0%|0|0|0|0|664|
|packages/coding-agent/src/workflow|645|0%|0|0|0|0|645|
|packages/ai/bench|601|5%|0|0|0|203|398|
|packages/coding-agent/src/secrets|597|50%|0|164|433|0|0|
|packages/coding-agent/src/deep-interview|489|0%|0|0|0|0|489|
|packages/coding-agent/src/rlm|431|13%|0|0|0|222|209|
|packages/coding-agent/src/master-mode|378|0%|0|0|0|0|378|
|packages/typescript-edit-benchmark/test|374|90%|214|160|0|0|0|
|packages/coding-agent/src/quick-lane|344|0%|0|0|0|0|344|
|packages/coding-agent/src/reminders|339|0%|0|0|0|0|339|
|packages/coding-agent/src/memory-backend|303|29%|0|112|0|0|191|
|packages/coding-agent/src/daemon|283|4%|0|0|0|44|239|
|packages/coding-agent/src/tool-discovery|257|91%|0|257|0|0|0|
