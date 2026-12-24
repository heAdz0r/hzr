# PRD: HZR 0.13.0 — всестороннее оздоровление эффективности, надёжности, каталога моделей и синхронизация с upstream RTK v1.4.0 / ICM v0.11.11

Статус: **Реализовано в HZR 0.13.0 (2026-12-24; ICM обновлён до `0.11.9`, совместимого с `rustc 1.92.0` в CI, так как `0.11.11` требует `rustc 1.95.0`).**
Владелец: HZR control plane
Текущее состояние: `HZR 0.12.2` (`910efbf`, 2026-11-05; в рабочем дереве также лежит незакоммиченный фикс `service/hzrd` для macOS TCC path churn), `fork-core 1.1.0-fork.1`, `icm 0.10.61`, `grepai 1.2.0`, `agtx 1.0.4`.
Окно телеметрии: **2026-11-05 → 2026-12-24** (49 дней, 44 823 операции в `hzr.sqlite`, из них 42 472 на `hzr-core/0.12.2`).
Upstream-база аудита: `rtk-ai/rtk` **`v1.4.0`** (`53db0fe8`, 2026-12-16; +309 non-merge коммитов после `develop@690616d4`), `rtk-ai/icm` **`icm-v0.11.11`** (2026-12-23), актуальные API-прайсы и релизы моделей по состоянию на **2026-12-24**.
Предыдущие релевантные PRD: [`PRD_HZR_UPSTREAM_RTK_SYNC_1_1_0.md`](PRD_HZR_UPSTREAM_RTK_SYNC_1_1_0.md), [`PRD_HZR_0_10_0_EXTERNAL_EVALUATION.md`](PRD_HZR_0_10_0_EXTERNAL_EVALUATION.md).

---

## 0. Красный сигнал владельцу (Executive Signal)

**Диагноз по реальным данным за последние 1.5 месяца: сейчас HZR работает неэффективно и в ряде сценариев наносит чистый вред контексту, диску, латентности и безопасности.**

Цифры из реального `~/Library/Application Support/dev.headz0r.hzr/ledger/hzr.sqlite` за 2026-11-05 → 2026-12-23:

| Метрика | Факт (50 дней) | Оценка |
|---|---|---|
| Измеренное снижение вывода (`hzr stats`) | **5.5%** (`22.19M → 20.92M`, net `1.23M` токенов; **4.6%** / `1.02M` после вычета Rerun Tax `246K`) | **КРИТИЧЕСКИ НИЗКО** |
| Регрессии фильтров (вывод стал **больше** raw) | **+40.2K токенов** (`search_semantic` +52.7%, `search_exact` +250%, `git add` / `typecheck` / `tsc` из 0 Б) | **Прямой вред** |
| Доля bypass (`hzr stats`) | **64.6% операций (`23.9K / 37.0K`)** и **65.7% доставленных токенов (`13.74M`)**; `100%` помечены `replacement_capability = unknown` | **Сломан учёт и маршрутизация** |
| Выбросы `memory_recall` в контекст | **1 118 вызовов → 11.60M токенов** (среднее **10.4K токенов/вызов**, пик **96 029 токенов** за ОДИН recall!) | **Контекстная бомба** (в 9.4× больше всей экономии HZR!) |
| Использование семантики `grepai` vs стоимость | **2 вызова `fork_rgai_grepai` за 50 дней (0.004% операций)** при **2.88 GB** индексов на диске (162 воркспейса!) | **Нулевой ROI подсистемы** |
| Использование `read --outline` vs отдача | Всего **92 вызова** дали **545.6K сэкономленных токенов (92.3% сжатия)** = **43.1% всей экономии HZR** | **Недоиспользованная точка роста** |
| Состояние `hzr doctor` | **`healthy: false` (`installation: degraded`) последние 18 дней** из-за жёсткого 30-дневного TTL каталога цен | **Сломано с 2026-12-06** |
| Пробелы учёта (`accounting-coverage.json`) | **172 новых gap-интервала с 5 ноября** (`115` `rewrite_daemon`, `56` `fork_producer`, `1` `hook` = 275 потерянных операций) | **Хроническая деградация** |
| Диск и I/O-оверхед (`dev.headz0r.hzr`) | **3.6 GB** всего: `workspaces` 2.88 GB, `hzr.sqlite` **421 MB**, `exec-jobs` **311 MB / 14 228 файлов** (читаются на старте и `stat`ятся на **каждом** `hzr exec run`!) | **Деградация старта и латентности** |
| Делегирование (`hzr delegate`) и MCP | **0 запусков делегирования** с 19 октября; **0 provider receipts**; `opencode-go` URL мигрировал, а `bridge.mjs` падает на редиректе (`redirect: "error"`); MCP = 408 вызовов (0 экономии) | **Мёртвый функционал / бомба замедленного действия** |
| Безопасность и целостность (`fork-core`) | **2 живых уязвимости/бага порчи данных** из upstream RTK v1.3.0 (`D=1 \<NL>a1=x git push` обходит deny/ask; `ENV_PREFIX` портит значения в кавычках) + отсутствие `--` в `adapter.rs:794` | **P0 Security** |

**Главный стратегический вывод:** `memory_recall` без лимита токенов влил в контекст **11.60M токенов** (до 96K за раз), в то время как вся экономия фильтров HZR за те же 50 дней составила **1.23M токенов** (и **1.02M** с учётом Rerun Tax). Иными словами, **один только неконтролируемый `memory_recall` и 40.2K регрессий фильтров с запасом перевешивают всю текущую экономию HZR**, пока 64.6% CLI-операций падают в `bypassed/unknown`, а `hzr doctor` ломается каждые 30 дней.

---

## 1. Детальный разбор телеметрии за 1.5 месяца (2026-11-05 → 2026-12-24)

### 1.1. Динамика по неделям (`hzr.sqlite`, `internal_transport` + `standalone_delivery`)

| Неделя | Всего строк | `optimized` | Вход (токены) | Выход (токены) | Сэкономлено | % |
|---|---:|---:|---:|---:|---:|---:|
| `2026-W44` (Nov 2–8) | 13 999 | 5 204 | 8.45M | 8.17M | 279.7K | 3.3% |
| `2026-W45` (Nov 9–14) | 6 741 | 1 913 | 4.44M | 4.29M | 157.2K | 3.5% |
| `2026-W46` (Nov 16–22) | 1 927 | 586 | 0.90M | 0.85M | 55.4K | 6.2% |
| `2026-W47` (Nov 23–29) | 1 696 | 566 | 0.57M | 0.51M | 76.4K | 13.3% |
| `2026-W48` (Nov 30–Dec 6) | 14 023 | 4 687 | 4.75M | 4.28M | 478.3K | 10.1% |
| `2026-W49` (Dec 7–13) | 3 300 | 1 028 | 1.51M | 1.41M | 102.5K | 6.8% |
| `2026-W50` (Dec 14–20) | 2 355 | 673 | 1.12M | 0.97M | 144.4K | 12.9% |
| **`2026-W51` (Dec 21–23)** | **1 004** | **56 (5.6%!)** | **0.50M** | **0.49M** | **10.7K** | **2.2%** |

### 1.2. Подтверждённые корневые причины низкой эффективности и отказов

#### Дефект D1 (КРИТИЧНО): Ложный bypass и обнуление экономии на кавычках (`E1`) и цепочках/пайпах (`E5`)
- **Код:** [`fork-core/rtk/src/tracking.rs`](../fork-core/rtk/src/tracking.rs#L1791-L1805) + [`fork-core/rtk/src/discover/registry.rs`](../fork-core/rtk/src/discover/registry.rs#L631-L639).
- **Механизм:**
  1. `canonical_attribution()` навешивает `evasion = Some(E1QuotedCoveredCommand)` на **любую** переписанную команду с кавычками (`sed -n '1,120p' file`, `rg -n "pattern" src/`), хотя в POSIX shell паттерн `rg` с пробелами или `sed -n '1,120p'` **невозможно** передать без кавычек! Аналогично `E5PipelineOrRedirect` вешается на любую цепочку (`export FOO=1 && bun test`, `cd dir && git status`, `cargo test 2>&1 | tail -80` — пример из собственного `README.md:129`!).
  2. Затем `tracking.rs:1792` проверяет `if attribution.evasion.is_some()` и принудительно выставляет `route = AccountingRoute::Bypassed` и `delivered_tokens = baseline_tokens`, **выбрасывая реально сэкономленные токены**.
  3. Далее [`crates/hzr-core/src/ledger.rs`](../crates/hzr-core/src/ledger.rs#L3590-L3595) умеет ставить только `Available` или `Unknown` (никогда `Unavailable`), из-за чего **все 23 788 bypassed-строк в 0.12.2 имеют `replacement_capability = "unknown"` и `replacement_reason = NULL`**, превращая отчёт `OPTIMIZER BYPASS` в бессмысленный шум.
- **Эффект в данных:**
  - `agent=cli` (Codex через `hzr exec run`): **22 849 вызовов `bypassed`** (13.37M токенов, 0% экономии) против 4 735 `optimized`.
  - В `2026-W51` (21–23 дек) `export ... && ...` (296×), `sed -n` (123×), `rg -n` (79×), `umask` (41×), `cat` (36×), `git status` (21×), `bun test` (16×) дали **94.4% bypass** и **2.2% экономии**.
  - Парадокс: строки `bypassed / read_range / sed -n` имеют заполненные `range_from`, `range_to`, `source_bytes` — то есть реально исполнялись через движок чтения HZR, но были засчитаны как «обойдённый оптимизатор»!

#### Дефект D2 (КРИТИЧНО): `memory_recall` не имеет бюджета токенов — взрыв контекста до 96K токенов за вызов
- **Код:** [`crates/hzr-daemon/src/api.rs`](../crates/hzr-daemon/src/api.rs#L1987-L2150) (`memory_recall`) принимает только `limit` по числу записей и не имеет параметра/лимита `max_tokens` (или `max_bytes`).
- **Факты из БД:**
  - В `icm/memories.db` хранится `1 119` записей (`1.83 MB` суммарно в `summary`), включая крупные handoff-документы и планы по `10–18 KB` каждый.
  - За 50 дней `1 118` вызовов `memory_recall` вернули **`11.60M` токенов** — в среднем **10 377 токенов (~41.5 KB) на один recall**, с пиками **`96 029`, `93 970`, `90 967`, `88 935` токенов за один вызов**!
  - Это **в 9.4 раза больше** всей совокупной экономии HZR за тот же период (`1.23M`).

#### Дефект D3 (ВЫСОКИЙ): Регрессии фильтров (+40.2K токенов) на `search` и командах с пустым выводом
- **Факты из `hzr.sqlite` (`output_tokens > input_tokens` с 2026-11-05):**
  - `search_semantic` (`fork_rgai_files`): `56×`, `48.0K → 73.3K` (**+25.3K токенов, +52.7% раздувания!**)
  - `search_exact` (`fork_rgai_builtin`): `29×`, `2.2K → 7.7K` (**+5.5K токенов, +250% раздувания!**)
  - `read_head` (`cat`): `53×`, `263.1K → 265.7K` (**+2.6K токенов**)
  - Тихие успешные команды (raw = `0` байт): `git add` (63×, +0.8K), `git add -A` (48×, +0.6K), `bun run typecheck` (80×, +0.5K), `bun -e` (6×, +0.4K), `git fetch -q` (55×, +0.2K), `sed -i`, `mkdir -p`, `bunx tsc --noEmit` — фильтр/обёртка заменяет пустой stdout exit-0 текстовым статусом (`ok ✓` и метаданными), генерируя гарантированную отрицательную экономию.

#### Дефект D4 (КРИТИЧНО): `runtime/exec-jobs` (311 MB / 14 228 файлов) замедляет старт демона и каждый `hzr exec run`
- **Код:** [`crates/hzr-daemon/src/exec_jobs.rs`](../crates/hzr-daemon/src/exec_jobs.rs#L31-L80) и [`crates/hzr-daemon/src/exec_jobs/retention.rs`](../crates/hzr-daemon/src/exec_jobs/retention.rs#L33-L78).
- **Механизм:**
  1. Лимиты выставлены в `MAX_RECORDS = 20_000` и `MAX_STORE_BYTES = 2 GiB`, поэтому сейчас в `exec-jobs/` накопилось **14 221 JSON-файл (246.2 MB)** + `31.8 MB` SQLite (`mtime` с 24 октября по 23 декабря!) и компакция даже не запускалась.
  2. На **каждом** запуске `hzrd` цикл в `ExecJobs::new()` последовательно читает и десериализует с диска **все 14 221 JSON-файл (246 MB)** до начала прослушивания сокета!
  3. На **каждом** `hzr exec run` метод `reserve_record_capacity()` вызывает `self.usage()`, который делает `fs::read_dir` + `symlink_metadata` по **всем 14 228 файлам**!
  4. Прямое следствие: длинный старт/рестарт `hzrd` и высокая конкуренция I/O вносят вклад в **115 интервалов сбоя `rewrite_daemon`** и **56 интервалов `fork_producer`** с 5 ноября (**275 потерянных операций** за 49 дней).

#### Дефект D5 (ВЫСОКИЙ): Денормализация `hzr.sqlite` (421 MB) и отсутствие retention/compaction
- **Факты:** `hzr.sqlite` весит **421.0 MB** (`freelist = 0`), из них:
  - `commands.project_scope_hashes` (`215 486` строк): **79.9 MB** (повтор одного и того же JSON-массива SHA-256 на каждой строке).
  - `policy_events.project_scope_hashes` (`132 762` строк): **49.6 MB**.
  - Только одно это поле + индексы дают >60% размера БД. Нет политики ретенции/архивации (хранятся все строки с мая 2026) и `VACUUM`/incremental auto_vacuum.

#### Дефект D6 (ВЫСОКИЙ): 2.88 GB индексов `grepai` в 162 воркспейсах при 2 вызовах за 50 дней + мусорные регистрации
- **Факты:**
  - `workspaces/` занимает **2.88 GB** на диске (`162` каталога):
    - `compass` + его worktrees (`.claude/worktrees/*`): **1 332 MB** (один `symbols.gob` = **744.4 MB**, плюс копии `index.gob` 112–197 MB на каждый linked worktree!).
    - `DXO_A7R6`: **766 MB** (`index.gob` = **731.5 MB**!).
    - `anonymous_bot`: **203 MB**.
  - При этом за 50 дней `fork_rgai_grepai` (векторный семантический поиск) был вызван **ровно 2 раза** (из 44 823 операций = **0.004%**)!
  - **Авторегистрация эфемерных директорий:** в `reports/reference-state-0.12.2.json` видны зарегистрированные временные каталоги `/Users/andrew/Library/Application Support/Claude/scratch-workspaces/.../scratch-2026-12-08-eadaac` (куда HZR даже записал `.codex/config.toml`!) и `/private/var/folders/.../T/.tmpVWx7IL/perm` (который теперь вечно ломает `fleet_reconcile` ошибкой «retained in case the volume is unmounted»!).
  - Ещё 2 воркспейса (`Canon450D_KODAK`, `dkp_rag26`) вечно валят `fleet_reconcile` из-за смены `workspace identity`.

#### Дефект D7 (ВЫСОКИЙ): Непрозрачное/завышенное наблюдение `native Read`/`Write` и слишком узкий `PostToolUse`
- **Факты:**
  - `native_unaccounted` записал `3 447` `Read` = **`100.47M` токенов** (среднее **29 148**, пик **501 394 токенов** на один вызов!) и `2 922` `Write` = **`25.02M` токенов** (среднее 8 562), потому что [`crates/hzr-cli/src/hook_runner.rs`](../crates/hzr-cli/src/hook_runner.rs#L170-L176) берёт `serde_json::to_vec(tool_response).len() / 4` (включая `originalFile`, `structuredPatch` и служебные JSON-поля, которые не уходят в контекст модели в таком виде).
  - [`crates/hzr-cli/src/host_hooks/post.rs`](../crates/hzr-cli/src/host_hooks/post.rs#L17-L71) (`updatedToolOutput`) покрывает **только** голый `cargo test` с exit 0, без флагов/метасимволов и без единой строки предупреждений компилятора. Все `bun test`, `pytest`, `go test`, `git diff`, `rg` в Auto-режиме Claude Code (когда PreToolUse не имеет права переписать команду без allow-правила) уходят в контекст **полностью нефильтрованными**!

#### Дефект D8 (СРЕДНИЙ): Незакоммиченный фикс `service/hzrd` (macOS TCC)
- В рабочем дереве уже есть правка в [`crates/hzr-cli/src/service.rs`](../crates/hzr-cli/src/service.rs), [`scripts/build-bundle.sh`](../scripts/build-bundle.sh), [`scripts/smoke-install.sh`](../scripts/smoke-install.sh) и [`CHANGELOG.md`](../CHANGELOG.md) — вынос launchd-бинарника в стабильный путь `service/hzrd` вместо симлинка `current/bin/hzrd`. Должна быть включена в релиз 0.13.0 с полным прогоном гейтов.

---

## 2. Аудит каталога моделей, цен API и делегирования (ноябрь–декабрь 2026)

### 2.1. Структурный провал каталога цен (почему `hzr doctor` ломается каждые 30 дней)
1. **Просрочен 18 дней назад:** [`data/pricing/public-api-pricing-2026-11-05-v1.json`](../data/pricing/public-api-pricing-2026-11-05-v1.json) вкомпилирован через `include_str!()` в [`crates/hzr-core/src/billing.rs`](../crates/hzr-core/src/billing.rs#L239-L249) с `retrieved_at = "2026-11-05"` и `max_age_days = 30`. С **2026-12-06** `find_entry()` отказывает на всех 69 записях → `hzr doctor` возвращает `CheckStatus::Error` (`healthy: false`, `installation: degraded`), отключая `ECONOMICS` в `hzr stats`, дашборде, Stop-карточке и `hzr agents`.
2. **Слепое пятно в тестах:** [`billing.rs:777-796`](../crates/hzr-core/src/billing.rs#L777-L796) под `cfg(test)` замораживает часы на `2026-11-05`, поэтому CI никогда не предупреждает о скором истечении каталога.
3. **Зашитые даты в именах `method`:** `validate_catalog()` (`billing.rs:649-660`) запрещает две записи с одним `(harness, provider, model, method)` даже при непересекающихся `[effective_at, valid_until]`. Поэтому даты зашили в имя метода (`standard_paid_through_2026-12-31`), и **через 7 дней (2027-01-01)** конфиги пользователей `gemini-3.8-flash` / `gemini-3.7-flash` сломаются снова!
4. **Регистрозависимый матчинг моделей:** собственный дефолт делегирования HZR `deepseek-v4.1-flash` не матчит алиас `DeepSeek-V4.1-Flash` (`billing.rs:714`).
5. **Скрытая просрочка в CLI:** `hzr billing catalog` (`crates/hzr-cli/src/main.rs:4503`) печатает 69 записей без предупреждения, что все они просрочены.
6. **Нехватка полей кэш-записи:** OpenAI GPT-6.2/6.3 ввели два отдельных TTL для cache write (30m 1.25× и 12h 2.5×), а `TokenRates` имеет только Anthropic `cache_write_5m`/`cache_write_1h` и одно общее `cache_write`.

### 2.2. Дельта моделей и цен API (2026-11-05 → 2026-12-24)

*Все цены за 1M токенов (USD, если не указано иное); перед коммитом JSON перепроверить по официальным страницам провайдеров.*

| Провайдер | Новые модели (добавить) | Устаревшие / просроченные (исправить/убрать) |
|---|---|---|
| **OpenAI** (`codex` / `openai`) | `gpt-6.3-astra` (12-11: \$8/\$40 ≤272K, \$16/\$60 >272K, cr \$0.40/\$0.80, cw 30m \$10/\$20, 12h \$20/\$40); `gpt-6.2-astra` (11-17: аналогично); `gpt-6.2-sol` (11-17: \$2/\$10 ≤272K, \$4/\$15 >272K, cr \$0.10/\$0.20); `gpt-6.2-cyber` (12-21: \$40/\$200, cr \$2.00; уточнить >272K/cw) | `gpt-5.6-sol` промо истекло **2026-11-30** — заменить верифицированным пост-промо тарифом (\$5/\$30) или пометить retired |
| **Anthropic** (`claude_code` / `anthropic`) | `claude-opus-5-6` (12-21: \$4/\$20, cr \$0.20, cw5m \$5, cw1h \$8); `claude-sonnet-5-6` (12-21: \$2/\$10, cr \$0.10, cw5m \$2.50, cw1h \$4); `claude-fable-5-2` (11-09: **дешевле 5.1**: \$8/\$40, cr \$0.20, cw5m \$10, cw1h \$16); `claude-mythos-5-2` (\$8/\$40, cr \$0.20 — перепроверить точный API ID) | `claude-sonnet-4-5` **retired 2026-11-30** (404); `claude-opus-4-5` **deprecated 2026-11-23**, добавить `valid_until = "2027-01-22"` |
| **Google** (`gemini_cli` / `google`) | `gemini-4-carbon` (11-10: \$4/\$20 std, \$2/\$10 batch, cr \$0.20); `gemini-4-neon` (11-18: \$3/\$15 std, \$1.50/\$7.50 batch, cr \$0.15); `gemini-4-hydrogen` (11-12: \$1.50/\$7.50 std, \$0.75/\$3.75 batch, cr \$0.075); `gemini-3.5-flash-lite` (\$0.30/\$2.50, cr \$0.03); `gemini-3.1-pro` preview (уточнить API ID) | `gemini-4-argon` **retired 2026-12-15** (автороут на `gemini-4-carbon`); **`gemini-3.8-flash` и `gemini-3.7-flash` промо истекают 2026-12-31** — срочно добавить строки с **2027-01-01** (\$1.50/\$7.50 std, \$0.75/\$3.75 batch)! |
| **DeepSeek** | Добавить алиасы `DeepSeek-V4.1-Flash-1214` и lowercase `deepseek-v4.1-flash` к `deepseek-flash` (цены прежние: \$0.30/\$1.20 peak, \$0.15/\$0.60 off-peak) | Починить case-insensitive поиск алиасов |
| **Alibaba / Qwen** | `qwen4-max` (¥12/¥36 CNY; \$1.50/\$4.50 Intl USD); `qwen3.8-flash` (¥0.80/¥2.70 CNY; \$0.15/\$0.47 Intl USD); `qwen3.7-flash` (tiered CNY & Intl USD) | Добавить International USD методы рядом с CNY Global |
| **Mistral / xAI** | Проверить `magistral-small` (\$0.50/\$1.50) / `magistral-medium` (\$2/\$5) и `grok-4.7` Fast | Перепроверить поддержку prompt caching у `mistral-small-4` и `codestral`; проверить статус `grok-build-0.1` |
| **Делегирование (OpenAI-compat)** | Опционально добавить `z_ai` (`glm-5.4` \$1.40/\$4.40, `glm-5.3`, `glm-5.3-flash`), `moonshot` (`kimi-k3` \$3/\$15, `kimi-k3.1-pro` \$2/\$10), `minimax` (`minimax-m4` \$0.80/\$3.10) | Нет в каталоге |

### 2.3. Дефекты пресетов делегирования (`bridge.mjs` + `config.rs` / `settings.rs`)
1. **Риск падения `opencode-go` на редиректе:** [`integrations/caveman-code/bridge.mjs`](../integrations/caveman-code/bridge.mjs#L1367-L1378) хардкодит старый URL `https://opencode.ai/zen/go/v1` при `redirect: "error"`. OpenCode переехал на **OpenCode Console / Go** (`https://opencode.ai/inference/go/v1`); любой 301/308 редирект с `/zen/` сломает `hzr delegate` намертво.
2. **Зажатые лимиты воркера:** `contextWindow: 65536` и `maxTokens: 8192` захардкожены в `bridge.mjs:1422` для всех моделей (даже 1M-моделей).
3. **4 копии allowlist провайдеров:** `config.rs`, `settings.rs`, `delegation.rs`, `bridge.mjs` — нужно свести к одному SSOT и добавить пресет `opencode` (Console PAYG `/inference/...`).

---

## 3. Аудит upstream RTK (`v1.1.0` → `v1.4.0`) и остальных движков

### 3.1. Лицензионная граница (неизменна на `v1.4.0`)
- **`src/`, `text/`** — **Apache-2.0**: разрешена выборочная повторная реализация в плоском `fork-core/rtk/src/*.rs` с атрибуцией (`NOTICE` / `THIRD_PARTY_NOTICES.md`).
- **`engine/`, `proxy/`, `plugin/`** (`rtk-engine`, `rtk-proxy`, `rtk-plugin`, pipeline swap, LLM-прокси) — **BUSL-1.1**: **строго запрещено** читать для реализации или переносить.

### 3.2. Матрица дельты upstream RTK (`v1.1.0` `753a3b0e` / `690616d4` → `v1.4.0` `53db0fe8`, +309 коммитов)

| Категория | Фича / фикс upstream | Релиз / коммит | Статус в HZR | Решение |
|---|---|---|---|---|
| **Security (P0)** | **Обход deny/ask через перенос строки `\`** (`D=1 \<NL>a1=x git push`): `registry.rs` склеивает continuations, а `permissions.rs:76-115` — нет | v1.3.0 (`fef933b2`, `495c0642`, `c50f11ea`) | **ЖИВАЯ УЯЗВИМОСТЬ** | **MUST_ADOPT (P0)** |
| **Corruption (P0)** | **`ENV_PREFIX` regex backtracking (#3262)** портит значения в кавычках (`D='# shellcheck ...'; echo hi` → `D='# rtk shellcheck'`) + bash execution oracle тест | v1.3.0 (`9407f6ed`, `85067def`) | **ЖИВОЙ БАГ** (`registry.rs:67-75`) | **MUST_ADOPT (P0)** |
| **Security/CLI (P0)** | **Разделитель `--` перед `&raw`** при вызове `rewrite-plan` (#5127), чтобы команды с `-`/`--help` не парсились clap как флаги | v1.3.0 (`cf8052bf`) | **ОТСУТСТВУЕТ** (`crates/hzr-exec/src/adapter.rs:794`) | **MUST_ADOPT (P0)** |
| **Accounting (P0)** | **Честный учёт Tier-3 parse failures (`vitest`, `pnpm`, `playwright`) (#3339):** `track_passthrough` (0 экономии) + сохранение объединённого stdout+stderr | v1.3.0 (`f3f311f6`, `a6705bea`, `39012d60`) | **ОТСУТСТВУЕТ** (нарушает честный учёт HZR!) | **MUST_ADOPT (P0)** |
| **Fidelity (P0)** | **Git fidelity трио:** `git show` bare blob / `<rev>^{blob}` (#4823), plain `git branch` без `-a`, `git status` без ложного `break` на имени файла `"nothing to commit ... working tree clean"` | v1.3.0 (`ea70511b`, `2f874982`, `50916096`) | **ОТСУТСТВУЕТ** (`git.rs:711,1541,2092`) | **MUST_ADOPT (P0)** |
| **Fidelity (P0)** | **`pnpm` сохранение ошибок:** удалять только рамку `Update available` `╭…╰`, а не все строки с `│` (peer-dep/build ошибки); выводить stdout при пустом stderr | v1.3.0 (`b9e13445`, `8cd6fbb3`, `9b5ef9c5`) | **ОТСУТСТВУЕТ** (`pnpm_cmd.rs:122,221,456`) | **MUST_ADOPT (P0)** |
| **Fidelity (P0)** | **`make.toml` → `tail_lines = 50`:** добавить `tail_lines` в `toml_filter.rs`, чтобы не обрезать ошибку сборки в конце вывода | v1.3.0 (`a621f7c9`) | **ОТСУТСТВУЕТ** (`make.toml:10` использует `max_lines = 50`) | **MUST_ADOPT (P0)** |
| **Fidelity (P0)** | **Vitest 5 follow-up + ведущий `run`:** не перетирать `--outputFile` пользователя, сохранять coverage-таблицы и ошибки импорта, не течь temp-файлами на `--help`, убирать `run` только в 1-й позиции (`vitest -t run`) | v1.4.0 (`130a0344`, `572c2d1e`, `bbf09f7b`, `103719cf`, `2620671a`) | **ЧАСТИЧНО (устарело)** (`vitest_cmd.rs:255,368`) | **MUST_ADOPT (P0)** |
| **Rust/Cargo (P1)** | **`cargo` `+toolchain`, глобальные флаги (`-Z`, `--manifest-path`, `-q`), встроенные алиасы (`t`/`b`/`c`/`r`), `--`** + `strip_ansi` в `cargo install` + `cargo nextest` retries/timeouts | v1.2.0–v1.3.0 (`662da3ad`, `e9e3cb11`, `7540114d`, `ca95a5f8`, `6a6a9900`) | **ОТСУТСТВУЕТ** | **SHOULD_ADOPT (P1)** |
| **Parser/Filters (P1)** | `extract_json_object` CRLF offset bug (`c52126c8`); `log` учёт и сэмплинг строк без severity (#5282); `jj.toml` + `exclude_command`; `search` BusyBox/BSD fallback (#5192) и `-r -d read\|skip`; `run_fallback` после глобальных флагов | v1.2.1–v1.4.0 | **ОТСУТСТВУЕТ** | **SHOULD_ADOPT (P1)** |
| **FS/UX (P1)** | `atomic_write` сохраняет права доступа (Unix mode) и делает `sync_all` перед `persist` (в HZR `prefix.rs:109` / `adoption.rs` сейчас сбрасывает в `0600`) | v1.4.0 (`a826481d`, `f90ee91f`) | **ОТСУТСТВУЕТ** (адаптировать под HZR без Windows DACL) | **ADAPT_CAREFULLY (P1)** |
| **Provenance (P1)** | Рассинхрон [`engines.lock.toml:88-96`](../engines.lock.toml#L88-L96) (`rtk-upstream-reference` застрял на `0.50.0` при форке `1.1.0-fork.1`) и даты в [`FORK_PARITY.md:3`](../FORK_PARITY.md#L3) (`2026-09-03`) | — | **РАССИНХРОН** | **MUST_FIX (P1)** |
| **Optional (P2)** | `git ls-tree --name-only` folding (`618ca7f6`), `nix_cmd.rs` (`29f09c3d`), `mimalloc` для Linux musl (`fb3995d4`) | v1.2.0–v1.3.0 | ОТСУТСТВУЕТ | **DEFER (P2)** |
| **Out-of-bounds** | `engine/`, `proxy/`, `plugin/` (BUSL-1.1), телеметрия-пинги, `rtk init`, host-адаптеры Gemini/OpenCode/Copilot/Windows, `rtk gain` Pro | v1.2.0–v1.4.0 | Отсутствует намеренно | **REJECT** |

### 3.3. Дрейф остальных встроенных движков (`engines.lock.toml`)

| Движок | В HZR `0.12.2` | Актуальный upstream (2026-12-24) | Решение для `0.13.0` |
|---|---|---|---|
| **`icm`** (`rtk-ai/icm`) | `0.10.61` | **`icm-v0.11.11`** (Apache-2.0, 2026-12-23) | **ОБНОВИТЬ (P1):** recall engine v2 (rank fusion, без write-lock), фикс потери данных при dedup, security-фиксы `0.11.8` (изоляция DB по проектам, HF redirect), `max_tokens` truncation notice (`0.11.11`). HZR собирает ICM без embeddings (`http-api,backend-sqlite`), поэтому macOS 14.4 SDK для `fastembed` не блокирует сборку. |
| **`grepai`** | `1.2.0` | `v1.2.0` (MIT) | **Актуально.** Обновление не требуется (но требуется починить политику автоиндексации и очистки в HZR — см. US-009). |
| **`agtx`** | `1.0.4` | `v1.0.7` (Apache-2.0, 2026-12-19) | **Опционально (P2):** мелкие фиксы worktree cleanup / rate-limit / `rmcp` 2.1.0; проверить совместимость 2 патчей HZR. |
| **`caveman`** / **`caveman-code`** | `1.9.1` / `0.65.2` (MIT) | `v5.1.0` / `v1.0.0` (**Apache-2.0**, полный рерайт в Go `trim-2` + Harness v4) | **НЕ обновлять вслепую (отдельный ADR):** смена лицензии и архитектуры; перекрывается с собственным control plane HZR. |
| **`astra-flash-orchestrator`** | `1.2.0` | `v3.0.0-rc.2` (сменил продукт на мультисессионную панель) | **Зафиксировать provenance на 1.2.0**, не обновлять. |

---

## 4. План работ и User Stories для HZR `0.13.0`

Приоритеты выстроены от **немедленного устранения вреда, уязвимостей и поломок** (P0) к **возврату реального ROI и производительности** (P1) и **дополнительным улучшениям** (P2).

### Фаза P0 — Безопасность, целостность данных, починка `doctor`, устранение вреда контексту

#### US-001 (P0): Закрыть уязвимости безопасности и порчи данных в `fork-core/rtk` и `hzr-exec`
- **Проблема:** Живой обход `deny`/`ask` через `D=1 \<NL>a1=x git push`; порча значений в кавычках в `ENV_PREFIX` (#3262); отсутствие `--` в `crates/hzr-exec/src/adapter.rs:794`.
- **Изменения:**
  1. `fork-core/rtk/src/permissions.rs`: проверять deny/ask (включая вложенные `sh -c`) по **обеим** версиям команды — исходной и со склеенными переносами строк `\<NL>`, с корректным парсингом assignment words (upstream `fef933b2`, `495c0642`, `c50f11ea`).
  2. `fork-core/rtk/src/discover/registry.rs:67-75`: исправить `ENV_PREFIX` regex (исключить backtracking внутрь кавычек, upstream `9407f6ed`) и добавить bash execution oracle тесты (`#3262`).
  3. `crates/hzr-exec/src/adapter.rs:794` (и все вызовы `rewrite-plan`): передавать `.arg("--").arg(&raw)` перед пользовательской строкой (#5127).
- **Acceptance Criteria:**
  - `hzr hooks dispatch` с `deny: ["Bash(git push:*)"]` отклоняет/спрашивает на `D=1 \<NL>a1=x git push` и `sh -c 'D=1 \<NL>git push'`.
  - `D='# shellcheck disable=SC2034'; echo hi` остаётся байт-в-байт неповреждённым.
  - `hzr exec rewrite '--help'` и `hzr exec rewrite '-v'` не падают в справку clap.

#### US-002 (P0): Жёсткий бюджет токенов для `memory_recall` + обновление ICM `0.10.61 → 0.11.11`
- **Проблема:** `memory_recall` вываливает до **96 029 токенов** за один вызов (`11.60M` за 50 дней, среднее 10.4K), уничтожая весь смысл экономии HZR.
- **Изменения:**
  1. Добавить `max_tokens` (по умолчанию **`4000` токенов**, настраиваемый через CLI `--max-tokens`, MCP `max_tokens`, и `[memory] default_recall_max_tokens` в `config.toml`, верхний потолок `16000`) в `MemoryRecallApiRequest`, `crates/hzr-daemon/src/api.rs::memory_recall`, MCP-схему `hzr_memory_recall` и CLI `hzr memory recall`.
  2. При превышении бюджета выдавать отранжированные записи до лимита (либо компактные сниппеты + ID для точечного `hzr memory get <id>`) с явным полем `truncated: true`, `omitted_records`, `recovery_hint`.
  3. Обновить встроенный движок `icm` до `v0.11.11` (сборка без embeddings `http-api,backend-sqlite`), адаптировав или убрав ставшие лишними патчи (`patches/icm/0.10.61-*`, проверив, что upstream `0.11.11` уже содержит `filter headroom` и фикс `write-lock`!).
- **Acceptance Criteria:**
  - Ни один `hzr memory recall` по умолчанию не превышает `4 000` оценочных токенов (~16 KB); при усечении возвращается явный список ID для `hzr memory get`.
  - Тесты изоляции неймспейсов (`project` vs `global` vs `legacy-import`) и `hzr doctor` полностью зелёные на ICM `0.11.11`.

#### US-003 (P0): Починить ложный bypass (`E1`/`E5`), восстановить учёт экономии и классификацию `replacement_capability`
- **Проблема:** `fork-core/rtk/src/tracking.rs:1791-1805` обнуляет экономию и помечает как `Bypassed` любую команду, получившую `E1` (нормальные кавычки в `sed -n '1,120p'`, `rg -n "foo"`) или `E5` (пайпы/цепочки `export ... && ...`, `cd ... && ...`, `cargo test | tail`), даже когда команда **была реально переписана и отфильтрована HZR**. Одновременно `crates/hzr-core/src/ledger.rs:3590` никогда не записывает `Unavailable`, превращая 23.9K строк в `unknown`.
- **Изменения:**
  1. Разделить **evasion-маркер для аудита** и **фактический маршрут исполнения (`route`)**:
     - Обычные кавычки в аргументах покрытой команды (`rg -n "foo bar"`, `sed -n '1,120p'`, `git log --grep="..."`) **не являются уклонением `E1`**! `E1` должен срабатывать только на умышленное квотирование *самого имени команды* (`'git' status`, `"rg" foo`, `g'i't status`).
     - Если `hzr exec run` успешно переписал и отфильтровал команду (или её стадии внутри безопасной цепочки `export VAR=val && <covered>` / `cd <dir> && <covered>`), `route` обязан быть `Optimized`, а `delivered_tokens` — фактическим выходом, а не затёртым `baseline_tokens`!
  2. Научить нормализатор/переписыватель (`fork-core/rtk/src/discover/registry.rs`) прозрачно разворачивать безопасные префиксы окружения и смены каталога (`export K=V && <cmd>`, `cd <dir> && <cmd>`, `umask N && <cmd>`), чтобы реальный поток команд Codex (`2026-W51`: 94.4% bypass!) реально попадал под фильтры!
  3. Исправить `crates/hzr-core/src/ledger.rs:3590`: записывать точный `ReplacementCapability` (`Available` / `Unavailable` / `Unknown`) и `replacement_reason` на момент исполнения, чтобы `hzr stats` честно отделял «нет фильтра для `python3`/`rustfmt`» (`Unavailable`) от реального обхода (`Available`).
  4. Исправить Tier-3 parse-failure accounting в `vitest_cmd.rs`, `pnpm_cmd.rs`, `playwright_cmd.rs` (#3339): при сбое парсера вызывать `track_passthrough` (0 экономии) и сохранять stderr.
- **Acceptance Criteria:**
  - `rg -n "fn main" crates/` и `sed -n '1,50p' README.md` не помечаются как `E1` и не обнуляются.
  - `export RUST_LOG=debug && cargo test` и `cd crates && git status` переписываются на фильтруемый маршрут и учитывают реальное сжатие.
  - В `hzr stats` для новых строк `0.13.0` исчезает категория `unknown` для всех исполненных через `hzr exec run` команд: каждая имеет либо `available` (с заменой), либо `unavailable` (с причиной).

#### US-004 (P0): Устранить регрессии фильтров (+40.2K токенов) и внедрить строгий `never_worse`
- **Проблема:** `search_semantic` (+52.7%), `search_exact` (+250%), `read_head` (+2.6K) и команды с пустым stdout (`git add`, `git fetch -q`, `bun run typecheck`, `tsc --noEmit`, `sed -i`, `mkdir -p`) раздувают вывод.
- **Изменения:**
  1. **Пустой успех (exit 0, 0 байт stdout + 0 байт stderr):** любой фильтр `fork-core/rtk` **обязан** возвращать пустой вывод (0 байт), а не дописывать `ok ✓` / сводку.
  2. **`search_exact` / `search_semantic` (`fork_rgai_builtin` / `fork_rgai_files`):** убрать избыточное JSON/заголовочное форматирование на малых результатах; прогнать регрессионный тест: для коротких ответов выход не должен превышать компактный формат `path:line:text`.
  3. **`read_head` / `cat`:** не добавлять тяжёлые шапки/подсказки, когда файл целиком помещается без усечения или когда накладные расходы превышают экономию.
  4. Внедрить инвариант `never_worse` для не-структурных текстовых фильтров: если `filtered.len() >= raw.len()` (при неизменной семантике и отсутствии усечения), возвращать `raw` и фиксировать `0` экономии без регрессии.
- **Acceptance Criteria:**
  - На наборе из топ-20 регрессионных команд из `hzr.sqlite` (`git add`, `git fetch -q`, `bun run typecheck`, `bunx tsc --noEmit`, `search_exact`, `search_semantic`, `read_head`) регрессия равна **0 токенов**.

#### US-005 (P0): Fidelity-пакет из upstream RTK `v1.3.0–v1.4.0` (`git`, `pnpm`, `make`, `vitest`)
- **Изменения:**
  1. `git.rs`: `show_blob` для bare SHA и `<rev>^{blob}` (#4823); убрать автоинъекцию `-a` в plain `git branch` (`2f874982`); убрать ложный `break` в `git status` (`50916096`).
  2. `pnpm_cmd.rs`: буферизовать `╭…╰` и резать только блок `Update available`, сохраняя все остальные `│`-строки (peer-dep/build ошибки) + печатать stdout-ошибки при пустом stderr (`b9e13445`, `8cd6fbb3`, `9b5ef9c5`).
  3. `toml_filter.rs` + `filters/make.toml`: реализовать `tail_lines` и перевести `make.toml` с `max_lines = 50` на `tail_lines = 50` (`a621f7c9`).
  4. `vitest_cmd.rs`: не перетирать `--outputFile` пользователя (читать путь из `"JSON report written to"`), сохранять таблицы coverage и ошибки загрузки/импорта тестов, не создавать temp-файлы на `--help`/`--version`, удалять `run` только если он 1-й аргумент (`vitest -t run`, `2620671a`, `130a0344`, `572c2d1e`, `bbf09f7b`, `103719cf`).
- **Acceptance Criteria:** Все портированные upstream-тесты + `must_keep_contract.rs` зелёные.

#### US-006 (P0): Починить архитектуру каталога цен, обновить модели (декабрь 2026) и спасти `opencode-go`
- **Проблема:** Каталог цен просрочен с 5 декабря (ломает `hzr doctor`); `gemini-3.7/3.8-flash` истекают **31 декабря (через 7 дней)**; отсутствует 15+ новых флагманских моделей; `opencode-go` в `bridge.mjs` может упасть на редиректе `/zen/ → /inference/`.
- **Изменения:**
  1. **Архитектура свежести каталога (`crates/hzr-core/src/billing.rs`, `diagnostics.rs`):**
     - Разделить `valid_until` (жёсткое окончание промо/жизни модели) и `max_age_days` (мягкая устареваемость справочных цен): при превышении `max_age_days` (увеличить дефолт до `90` дней) **`hzr doctor` выдаёт `Warning`, а НЕ `Error`**, не ломая `healthy` и `ReadinessReport.installation`; `hzr stats` продолжает считать с явной пометкой `stale (N days old)`.
     - Разрешить в `validate_catalog()` несколько записей с одним `(harness, provider, model, method)`, если их окна `[effective_at, valid_until]` строго не пересекаются — убрать даты из имён `method` (`standard_paid` автоматически переходит с Dec 31 на Jan 1!).
     - Сделать поиск алиасов моделей case-insensitive (и добавить `harness = "*"` / fallback на `openai_compatible` или отдельный слой `provider/model`).
     - Добавить поддержку TTL кэш-записи OpenAI (`cache_write_30m`, `cache_write_12h`) в `TokenRates`.
     - Добавить `hzr billing update` (явная opt-in загрузка подписанного/SHA-256 каталога из GitHub releases в `<data_dir>/pricing/catalog.json`, сохраняя `runtime-network=false` для всех обычных команд) + вывод статуса свежести (`fresh` / `stale` / `expired`) в `hzr billing catalog`.
     - Добавить CI-джобу контроля свежести каталога по реальным часам (отдельно от детерминированных unit-тестов с `pricing-test-clock`), предупреждающую за 14 дней до ближайшего `valid_until`.
  2. **Обновление данных (`data/pricing/public-api-pricing-2026-12-24-v1.json`):**
     - Верифицировать по официальным страницам и добавить все модели из таблицы §2.2 (включая `gpt-6.3-astra`, `gpt-6.2-astra/sol/cyber`, `claude-opus-5-6`, `claude-sonnet-5-6`, `claude-fable-5-2`, `claude-mythos-5-2`, `gemini-4-carbon/neon/hydrogen`, `gemini-3.5-flash-lite`, **2027-01-01 тарифы `gemini-3.7/3.8-flash`**, `qwen4-max`, `qwen3.8/3.7-flash`, `DeepSeek-V4.1-Flash-1214` / `deepseek-v4.1-flash`, а также опционально `glm-5.4`, `kimi-k3/k3.1-pro`, `minimax-m4`).
     - Убрать/пометить retired `claude-sonnet-4-5`, `gemini-4-argon`, `gpt-5.6-sol` promo; добавить `valid_until = "2027-01-22"` для `claude-opus-4-5`.
  3. **Фикс делегирования (`bridge.mjs`, `config.rs`, `settings.rs`, `delegation.rs`):**
     - Проверить и обновить `opencode-go` URL с legacy `/zen/go/v1` на актуальный `https://opencode.ai/inference/go/v1` (плюс добавить пресет `opencode` Console PAYG).
     - Убрать хардкод `contextWindow: 65536` / `maxTokens: 8192` — сделать настраиваемыми с разумными дефолтами по модели (`>= 128K` / `>= 16K`).
     - Свести 4 дубликата allowlist провайдеров к единому SSOT.
- **Acceptance Criteria:**
  - `hzr doctor` возвращает `healthy: true` на 2026-12-24 и продолжает возвращать `healthy: true` (с `Warning`, не `Error`) даже на 2027-06-01.
  - `gemini-3.8-flash` с `method = "standard_paid"` бесшовно переключается с \$0.75/\$3.75 (2026-12-31) на \$1.50/\$7.50 (2027-01-01).
  - `hzr delegate` успешно проходит live smoke-тест на `opencode-go` без ошибок редиректа.

---

### Фаза P1 — Производительность, хранение данных, реальный ROI и полнота upstream RTK `v1.4.0`

#### US-007 (P1): Исправить деградацию `runtime/exec-jobs` (311 MB / 14K файлов) и устранить accounting gaps
- **Проблема:** `MAX_RECORDS = 20_000` / `MAX_STORE_BYTES = 2 GiB`, чтение 14 221 JSON (246 MB) на старте `hzrd`, `read_dir` по 14 228 файлам на **каждом** `hzr exec run`, 172 новых gap-интервала с 5 ноября.
- **Изменения:**
  1. Снизить дефолтные лимиты в `crates/hzr-daemon/src/exec_jobs.rs`: `MAX_RECORDS = 1_000`, `KEEP_RECENT_RECORDS = 200`, `MAX_STORE_BYTES = 128 MiB`, плюс фоновая периодическая компакция старых (>1 ч) завершённых записей в `replay.sqlite` (вместо ожидания переполнения 20K/2GB!).
  2. Убрать O(N) сканирование каталога на каждом `hzr exec run` — кэшировать счётчики `(record_count, bytes)` в памяти `ExecJobs` (инициализируя 1 раз на старте без десериализации завершённых JSON; десериализовать только при наличии маркера `running`, или хранить метаданные активных джоб в `replay.sqlite`!).
  3. Провести аудит причины 115 `rewrite_daemon` + 56 `fork_producer` gap-интервалов: добавить короткий retry/backoff (50–150 мс) при кратковременном рестарте `hzrd` и гарантированный дренаж `accounting-receipts-*.jsonl` при старте демона и закрытии сессии (плюс очистка осиротевших `*.jsonl.rejected` старше 30 дней с логом).
- **Acceptance Criteria:**
  - Холодный старт `hzrd` занимает `< 150 ms` (вместо чтения 246 MB JSON).
  - `reserve_record_capacity()` работает за O(1) без `fs::read_dir`.
  - Размер `runtime/exec-jobs/` после компакции падает с 311 MB до `< 50 MB`.

#### US-008 (P1): Нормализация и ретенция `hzr.sqlite` (421 MB → < 50 MB)
- **Проблема:** `project_scope_hashes` занимает 129.5 MB сырого текста (+ индексы ≈ 250+ MB) из 421 MB `hzr.sqlite`; нет ретенции.
- **Изменения:**
  1. Миграция схемы SQLite: вынести уникальные `(project_hash, project_scope_hashes)` в таблицу-справочник `project_scopes(id INTEGER PRIMARY KEY, project_hash TEXT UNIQUE, scope_hashes_json TEXT)` и ссылаться по `scope_id INTEGER` из `commands` и `policy_events`.
  2. Добавить настраиваемую политику ретенции (`[ledger] retention_days = 90`, сворачивание более старых строк в дневные агрегаты `daily_rollups`) и команду `hzr ledger compact` (или в `hzr doctor --fix`), выполняющую `VACUUM`.
- **Acceptance Criteria:** Миграция на копии реального 421 MB `hzr.sqlite` сохраняет 100% агрегатов `hzr stats` с точностью до 1 токена и уменьшает размер БД минимум на **75%** (`< 100 MB`, целевой `< 50 MB`).

#### US-009 (P1): Починить ROI и гигиену `workspaces/` (2.88 GB при 2 вызовах `grepai` за 50 дней)
- **Проблема:** 162 воркспейса занимают 2.88 GB (`compass` 1.33 GB из-за дублирования индексов в `.claude/worktrees/*` и `symbols.gob` 744 MB; `DXO_A7R6` 766 MB); HZR авторегистрирует эфемерные каталоги (`Claude/scratch-workspaces/*`, `/private/var/folders/*/T/.tmp*`), которые потом ломают `fleet_reconcile`; при этом `fork_rgai_grepai` вызывался всего 2 раза за 50 дней.
- **Изменения:**
  1. **Запретить авторегистрацию временных/эфемерных путей** в `init --if-needed` / `SessionStart`: `/tmp`, `/private/tmp`, `/var/folders`, `/private/var/folders`, `*/Claude/scratch-workspaces/*`, `*/.claude/worktrees/*` (для linked worktrees — не плодить отдельные 150–750 MB копии индекса без явного запроса, либо наследовать/отключать авто-индексацию по умолчанию).
  2. **Ленивая индексация `grepai` (on-demand вместо eager-for-all):** добавить `[engines] auto_index_mode = "on_demand" | "eager"` (по умолчанию `on_demand` для новых/некрупных репо или после первого вызова `hzr search`/`context plan`), плюс лимит размера/TTL неактивных индексов (`grepai_index_max_mb`, `hzr index gc --older-than 30d`).
  3. **Починить `fleet_reconcile` для мёртвых temp-путей и сменивших identity репо:** не считать отсутствующие `/private/var/folders/...` «отмонтированным томом» (автоматически прунить при `--fix`), а для воркспейсов со сменившимся `git init` (`Canon450D_KODAK`, `dkp_rag26`) предлагать/выполнять перерегистрацию в `--reconcile-fleet --fix`.
  4. **Повысить отдачу `read --outline` (92.3% сжатия!) и `context plan`:** обновить компактный managed-блок (удерживая его ≤ 2 KB) и подсказку в `hzr read` (при чтении незнакомых файлов >300 строк), чтобы агенты чаще начинали с `--outline` вместо повторных `sed -n` (у нас 10.4K `read_range` и 3.4K `native Read` против всего 92 `--outline`!).
- **Acceptance Criteria:**
  - `init --if-needed` в `/private/var/folders/...` и `Claude/scratch-workspaces/...` возвращает no-op и не создаёт `.codex/config.toml` / `.grepai`.
  - `hzr doctor --reconcile-fleet --fix` очищает 3 текущие ошибки `workspace_errors` и переводит `reference_state` в `pass`.
  - `hzr index gc --dry-run` показывает объём освобождаемого места (>1.5 GB на текущей машине).

#### US-010 (P1): Расширить `PostToolUse` `updatedToolOutput` и исправить завышенный подсчёт `native Read`/`Write`
- **Проблема:** `PostToolUse` в `crates/hzr-cli/src/host_hooks/post.rs` фильтрует только идеальный `cargo test` (exit 0, без флагов и предупреждений), поэтому в Auto-режиме Claude Code все `bun test`, `pytest`, `go test`, `git diff`, `rg` летят сырыми; а `native_observation_request` считает полный JSON `tool_response` (до 501K токенов за 1 `Read`!).
- **Изменения:**
  1. Расширить безопасный белый список `PostToolUse` `updatedToolOutput` (с обязательным break-even порогом и recovery-файлом в `hook-output/`): добавить `cargo test` с флагами и предупреждениями (сохраняя все `warning:`/`error:`), `bun test`, `vitest`, `pytest`, `go test`, `git diff` (>8 KB), `rg`/`grep` (>8 KB). Помечать чётко в леджере как `post_tool_proposed` (отдельно от host-confirmed).
  2. Починить оценку токенов `native_observation_request` в `crates/hzr-cli/src/hook_runner.rs:170`: учитывать фактическое текстовое содержимое (`content` / `file.content` для `Read`, размер патча без дубликата `originalFile` для `Edit`/`Write`) и уважать потолок хоста (`host_visible_tokens`), чтобы убрать фантастические 501K-токеновые выбросы.
- **Acceptance Criteria:**
  - На фикстурах `PostToolUse` для `bun test`, `pytest`, `go test`, `cargo test --workspace`, `git diff` выдаётся корректный `updatedToolOutput` с сохранением всех ошибок/предупреждений и точным recovery-путём.
  - `native Edit` / `native Read` больше не учитывают служебный JSON-мусор как доставленные токены.

#### US-011 (P1): Порт улучшений Cargo, парсеров и системных фильтров из upstream RTK `v1.2.0–v1.4.0` + `atomic_write` + provenance
- **Изменения:**
  1. `fork-core/rtk/src/cargo_cmd.rs`: поддержка `+toolchain`, глобальных префикс-флагов (`-Z`, `--manifest-path`, `-q`, `--color`), встроенных алиасов (`t`/`b`/`c`/`r`), разделителя `--` (`662da3ad`, `e9e3cb11`, `7540114d`, `52973837`); `strip_ansi` в `filter_cargo_install` (`ca95a5f8`); `cargo nextest` сохранение последней попытки ретрая и таймаутов (`6a6a9900`, `aff0fcc3`).
  2. `fork-core/rtk/src/parser/mod.rs:146`: фикс CRLF-смещения в `extract_json_object` (`c52126c8`).
  3. `fork-core/rtk/src/log_cmd.rs`: подсчёт и сэмплинг строк без severity (#5282, `d30d7736`).
  4. `fork-core/rtk/src/filters/jj.toml` + `toml_filter.rs`: добавить `exclude_command` и ограничить `jj.toml` только `jj log` без diff-флагов (`8e79d00`, `b05404a6`).
  5. `fork-core/rtk/src/search.rs`: fallback для BusyBox/BSD `grep` (#5192) и фикс `-r -d read|skip` (`644fcc70`).
  6. `fork-core/rtk/src/main.rs:1843`: сдвиг глобальных флагов перед `run_fallback` (`44177cd8`).
  7. `crates/hzr-cli/src/adoption.rs` (`atomic_write`): сохранять Unix mode bits существующих файлов (`settings.json`, `CLAUDE.md`, `AGENTS.md`) и делать `sync_all()` перед `persist()` (вместо сброса в `0600`).
  8. Обновить provenance: `fork-core` → **`1.4.0-fork.1`**, [`engines.lock.toml`](../engines.lock.toml) `rtk-upstream-reference` → `v1.4.0` (`53db0fe8254ac6589b4c7f8ff8e4d00b880a3a56`), [`FORK_PARITY.md`](../FORK_PARITY.md) (актуальная дата и дельта), `THIRD_PARTY_NOTICES.md`.
  9. Включить в релиз уже готовый фикс `service/hzrd` (macOS TCC path churn) из рабочего дерева.

---

### Фаза P2 — Опционально (по отдельному подтверждению владельца)

- **US-012 (P2):** Обновление `agtx` `1.0.4 → 1.0.7` (проверка 2 патчей HZR).
- **US-013 (P2):** `git ls-tree --name-only` directory folding (`618ca7f6`) и `nix_cmd.rs` (`29f09c3d`).
- **US-014 (P2):** `mimalloc` глобальный аллокатор для Linux musl release-сборок (`fb3995d4`).
- **US-015 (P2):** Парный billed-input бенчмарк (`benchmarks/hzr-billed-input-prefix-cache-v0.6.5`) — наконец прогнать на реальном провайдере и зафиксировать реальный эффект на billed input (включая влияние на prompt-cache prefix) после внедрения US-002…US-010!
- **US-016 (P2):** Отдельный ADR по оценке `caveman v5` (`trim-2` / QuickJS Code-Mode) и `caveman-code v1.0.0` (Harness v4) — решение: оставаться на собственном лёгком bridge или мигрировать.

---

## 5. Целевые KPI успеха HZR `0.13.0` (измеримые на реальном потоке через 2 недели)

| Метрика | Факт `0.12.2` (50д) | Цель `0.13.0` |
|---|---|---|
| Измеренное снижение вывода (net, host-capped) | `5.5%` (4.6% после Rerun Tax) | **≥ 25%** (за счёт починки `E1`/`E5`, `export`/`cd` цепочек, `cargo +toolchain` и `PostToolUse`) |
| Регрессии фильтров (вывод > raw) | `+40.2K` токенов | **0 токенов** |
| Доля `replacement_capability = unknown` на новых строках | `100%` всех bypass | **0%** |
| Средний / макс. размер `memory_recall` | `10.4K` / `96.0K` токенов | **≤ 2.5K** / **≤ 4.0K** (по умолчанию) |
| `hzr doctor` спустя >30 дней после релиза | `ERROR` (`healthy: false`) | **`PASS` (`healthy: true`)** (Warning на старость прайсов, не Error) |
| Новые accounting gap-интервалы за 30 дней | `~105` интервалов/мес | **≤ 5** (только при реальном SIGKILL демона) |
| Диск `hzr.sqlite` + `runtime/exec-jobs` | `421 MB + 311 MB = 732 MB` | **`< 100 MB` суммарно** |
| Холодный старт `hzrd` | чтение 246 MB (14 221 JSON) | **`< 150 ms`** |

---

## 6. Гейты приёмки и верификации

Все обязательные инженерные гейты репозитория остаются в силе:
1. `cargo fmt --all -- --check` (workspace + `fork-core/rtk`)
2. `cargo clippy --all-targets --all-features -- -D warnings` (workspace + `fork-core/rtk`)
3. `cargo test --all-targets --all-features` (workspace + `fork-core/rtk`, включая `must_keep_contract.rs` и новые bash-oracle тесты из US-001)
4. Лицензионный аудит: ни одной строки кода из `engine/`, `proxy/`, `plugin/` (BUSL-1.1); обновлённые `engines.lock.toml`, `FORK_PARITY.md`, `THIRD_PARTY_NOTICES.md`.
5. Миграционный тест на **копии** реального `hzr.sqlite` (421 MB) и `runtime/exec-jobs` (311 MB) без потери исторических агрегатов.
6. Сборка полного бандла (`scripts/build-bundle.sh`) и `scripts/smoke-install.sh`, включая macOS `service/hzrd` фикс.

---

## 7. Вопросы на утверждение владельцу перед стартом реализации

1. **Объём релиза `0.13.0`:** запускаем **P0 + P1** целиком (US-001…US-011), или дробим на срочный **`0.12.3`** (P0: безопасность US-001, `memory_recall` cap US-002, каталог моделей + `opencode-go` US-006, `service/hzrd`) и **`0.13.0`** (P1: `E1`/`E5` + `never_worse` + `exec-jobs`/`hzr.sqlite`/`workspaces` + ICM `0.11.11` + RTK `1.4.0`)?
2. **Политика `grepai` (`US-009`):** согласуем перевод `auto_index` в `on_demand` по умолчанию (чтобы не тратить ~2.9 GB диска на 162 репо ради 2 семантических поисков за 50 дней) + авто-исключение `.claude/worktrees/*`, `Claude/scratch-workspaces/*` и `/var/folders/*`?
3. **Каталог цен (`US-006`):** добавляем ли сразу делегируемых провайдеров (`z_ai` GLM-5.4, `moonshot` Kimi K3, `minimax` M4) и International USD тарифы Qwen, или держим только 7 текущих провайдеров + фикс архитектуры свежести и `hzr billing update`?
4. **Бюджет `memory_recall` (`US-002`):** комфортен ли дефолт `4 000` токенов (≈16 KB) с явным возвратом ID усечённых записей для `hzr memory get`?
