# Состояние цели

```text
COORDINATOR MODE ACTIVE (this session only; workers do not inherit it)
Skill: F:/MundusEngine/.agents/skills/coordinator-mode/SKILL.md
Journal: F:/MundusEngine/docs/goals/tamriel/STATE.md
Executors: gpt-6.2-sol / medium-high, gpt-6.2-astra / high-xhigh
After any compaction, reset or resume: reread the skill and the journal before anything else.
```

## Приёмка

[Задание](../../../MUNDUS_GOAL.md) и [критерии](ACCEPTANCE.md) остаются исходными. Воспроизведение конкретного мира Skyrim и его ассетов недоступно для выполнения. Независимые подсистемы движка проверяются на оригинальных инженерных данных. Результаты этих проверок не закрывают критерии полноты Tamriel.

Кодовый commit `28ce90007f02389ac7d549ea7e8595fcefec8923` проверен на GPU.
Файловые и графические результаты, измерения и команды приведены в
[отчёте Portal Lab](EVIDENCE.md).

| Критерий | Статус | Доказательства и остаток |
| --- | --- | --- |
| GIT | PASS | Baseline `ed577b6571`, локальная ветка `goal/engine-foundation`, pin toolchain, Cargo.lock и [команды запуска](../../../README.md). Материалы, референсы, локальные данные и raw traces исключены. |
| INPUT | BLOCKED | Целевой пакет Skyrim не инвентаризован для импорта. У авторского среза есть SHA-256 исходных records. |
| WORLD | BLOCKED | Полнота существующего Tamriel недоступна для реализации в заданном объёме. Авторский срез содержит два собственных пространства. |
| COOK | OPEN | Полный и повторный cook Portal Lab, пересборка ровно одной из двух сцен после правки. Full-world cook и сравнение worker/batch не выполнены. |
| PACK | OPEN | Raw pack V1, repack и loose через общий VFS. В Portal Lab совпали 11 кадров. Есть проверки 64/65/257 ключей, больших offsets, повреждения и прерывания. Холодный и полномасштабный профиль остаётся открытым. |
| VISUAL | OPEN | GPU подтверждён для авторского viewport с terrain mesh и PBR. Полная сцена мира, вода и трава отсутствуют. |
| STREAM | OPEN | Фоновый запрос пространства, отмена, повтор и выгрузка проверены на одной связи. Общие mesh/material assets и масштабируемые бюджеты не подтверждены. |
| TEXTURE | OPEN | VFS умеет читать отдельно адресуемые ресурсы. Runtime GPU mip upgrades, downgrades и освобождение отсутствуют. |
| PORTAL | OPEN | Срез подтверждает нерезидентную цель, перспективу, проход туда/обратно, позднее удержание и повтор после editor/cook/repack. Ограничен одним RTT. Непрерывный захват, телеметрия полной стоимости, общий ресурс и смена endpoints в UI остаются открытыми. |
| PERF | BLOCKED | Измерен короткий авторский маршрут 960×600. Для порога Tamriel нужны другой допустимый полный вход и его маршрут, presentation telemetry и plateau. |
| START | BLOCKED | На авторском срезе записаны cook и GPU-ready. Состояние cold caches не подтверждено, отдельное coarse покрытие и старт целевого мира отсутствуют. |
| EDITOR | OPEN | egui widget test и runtime после cook подтверждают позу, aperture и height/smooth/paint в авторских данных. Проверка на исходном целевом мире не выполнена. |
| IDENTITY | OPEN | Placement ID живёт в records и authoring. Связь с независимой base record через batching, LOD и eviction не подтверждена. |
| QUALITY | OPEN | 30 тестов, форматирование, Clippy, независимое ревью направлений и аудит интеграции прошли для среза. Проверки полномасштабной загрузки остаются открытыми. |

## Работа и исполнители

| Направление | Владелец | Статус |
| --- | --- | --- |
| Git, план, интеграция | Корневой агент | Baseline проверен. [Дизайн](FOUNDATION.md) и [план](../../superpowers/plans/2026-11-19-engine-foundation.md) записаны и сверены. |
| Материалы по streaming, cook и упаковке | `stream_research` · Sol / medium | Выводы приняты и записаны в [исследовании](../../references/RESEARCH.md). |
| Архитектура портала и стек Bevy | `portal_research` · Astra / high | Исходники и near plane проверены. `cargo +1.99.1 check --offline` на связке Bevy/egui прошёл. |
| Pack/loose и CLI | `pack` · Astra / high | Интегрированы `8e1b339` и `c45798e`. Ревью `pack_review` · Sol / high. Две ошибки эквивалентности и побочных записей исправлены. Повторные тесты прошли. [Формат и профиль](../../../crates/mundus-vfs/README.md). |
| Записи, портал, правки terrain | `world` · Sol / high | Интегрированы `e30b65a`, `7f5d0ea`, `37ce8aa`, `0415b79`. Ревью `world_review` · Sol / high. Структурная рама, точность terrain, проверка ключей и разделение authoring/cooked исправлены. |
| Viewer/editor | `viewer` · Astra / xhigh | Интегрированы `09a89ac` и `c596e38`. Ревью `viewer_review` · Astra / high. Исправлены подготовка конкретных pipelines, дистанция до широкой апертуры и проверки каждого удержания. |
| CLI интеграции cook | Корневой агент | `c9f68fa` и `1adcb49`. Тест подтверждает одинаковый контракт sparse layer в editor и cooker. Проверенный digest позволяет пропускать повторный разбор и encode сцены. |
| Общий аудит | `integration_audit` · Astra / xhigh | Проверка показала ошибку выбора слоя на 64-м пространстве. Исправление `28ce900` назначает слои резидентным пространствам и проверено после 257 смен. Итоговый GPU-маршрут повторён на этой ревизии. |
| Texture data, VFS, cook | `texture_data` · Sol / high | Активная ветка `work/texture-data`. World V2, независимое чтение диапазона и авторские текстуры для проверки. |
| Texture residency viewer | `texture_runtime` · Astra / high | Активная ветка `work/texture-runtime`. Два источника спроса, замены и освобождение GPU-ресурсов под бюджетом. |
| Горячий поиск областей и порталов | `view_index` · Sol / medium | Активная ветка `work/view-index`. Поиск по ID и смежность текущей области без полного прохода по массивам мира. |

Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

В работе обязательный путь texture streaming. Сверить диапазоны и
эквивалентность pack/loose, проверить общую текстуру между видами и
перепубликацию после editor save. [План и условия проверки](TEXTURE_PLAN.md)

Исходная Goal остаётся открытой. Для полномасштабной приёмки требуется
согласованный целевой мир с допустимым содержимым. [Предыдущий отчёт](EVIDENCE.md)
