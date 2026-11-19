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

Текущий кодовый commit `63cbd18664125722e01bf23e3a0a8be36861648c` прошёл
packed, loose, edited и limited GPU-маршруты. Результаты, исходы и
команды приведены в [отчёте texture streaming](TEXTURE_EVIDENCE.md).
Предыдущая база на `28ce900` записана в [отчёте Portal Lab](EVIDENCE.md).

| Критерий | Статус | Доказательства и остаток |
| --- | --- | --- |
| GIT | PASS | Baseline `ed577b6571`, локальная ветка `goal/engine-foundation`, pin toolchain, Cargo.lock и [команды запуска](../../../README.md). Материалы, референсы, локальные данные и raw traces исключены. |
| INPUT | BLOCKED | Целевой пакет Skyrim не инвентаризован для импорта. У авторского среза есть SHA-256 исходных records. |
| WORLD | BLOCKED | Полнота существующего Tamriel недоступна для реализации в заданном объёме. Авторский срез содержит два собственных пространства. |
| COOK | OPEN | Полный и повторный cook Portal Lab, пересборка одной из двух сцен после правки и сохранение extents двух текстур. Full-world cook и сравнение worker/batch не выполнены. |
| PACK | OPEN | Raw pack V1, repack и loose через общий VFS. В Portal Lab совпали 13 пар кадров, проверены диапазоны mip, 64/65/257 ключей, большие offsets, повреждение и прерывание. Профиль холодного и полного мира остаётся открытым. |
| VISUAL | OPEN | GPU подтверждён для авторского viewport с terrain mesh и текстурированными PBR-материалами. Полная сцена мира, вода и трава отсутствуют. |
| STREAM | OPEN | Пространственный запрос, отмена, повтор и выгрузка проверены на одной связи. Горячее планирование порталов использует смежность, текстуры дедуплицируются между видами. Общие mesh/material assets и масштабируемые бюджеты остаются открытыми. |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | Срез подтверждает нерезидентную цель, перспективу, проход туда/обратно, позднее удержание и повтор после editor/cook/repack. Подтверждена общая GPU-текстура у главного и portal view. Ограничен одним RTT. Непрерывный захват, телеметрия полной стоимости и смена endpoints в UI остаются открытыми. |
| PERF | BLOCKED | Измерен короткий авторский маршрут 960×600. Для порога Tamriel нужны другой допустимый полный вход и его маршрут, presentation telemetry и plateau. |
| START | BLOCKED | На авторском срезе записаны cook, GPU-ready и подтверждённый непустой readback. Состояние cold caches не подтверждено, отдельное coarse покрытие и старт целевого мира отсутствуют. |
| EDITOR | OPEN | egui widget test и runtime после cook подтверждают позу, aperture и height/smooth/paint в авторских данных. Проверка на исходном целевом мире не выполнена. |
| IDENTITY | OPEN | Placement ID живёт в records и authoring. Связь с независимой base record через batching, LOD и eviction не подтверждена. |
| QUALITY | OPEN | 42 теста, форматирование, Clippy и независимое ревью прошли для среза. Первая фактическая проверка снимка и валидатор texture trace вынесены в явные этапы. Проверки полномасштабной загрузки остаются открытыми. |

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
| Texture data, VFS, cook | `texture_data` · Sol / high | Интегрирован `70b408b`. World V2, адресные чтения, PNG converter и два оригинальных ресурса. |
| Texture residency viewer | `texture_runtime` · Astra / high | Интегрированы `bd541ed` и `c6673b3`. Два источника спроса, замены и освобождение GPU-ресурсов под бюджетом. |
| Горячий поиск областей и порталов | `view_index` · Sol / medium | Интегрирован `ca7c299`. Поиск по ID и смежность текущей области без полного прохода по массивам мира. |
| Ревью texture streaming | `texture_review` · Astra / high | В `c6673b3` исправлен тупик downgrade. В `63cbd18` проверяются readback и полные цепочки событий. Отрицательные контроли для false eviction и незаконченного ограниченного запроса отклонены. |
| Записи окружения | `environment_data` · Sol / high | Интегрирован `b1e2cfb`. World V3, authored water, grass, sun и общая выборка terrain. |
| Рендер окружения | `environment_render` · Astra / high | Интегрированы `047d540` и `b1f73ca`. Water normals, batched grass и готовность directional shadows при смене камеры. Проверяются численные крайние случаи и фактические очереди теневых команд. |
| Контрольные кадры окружения | `environment_route` · Sol / high | Интегрированы `93890c3` и `4a5fa36`. Пары фаз воды и теней обязательны для Portal Lab. Добавлен тест отказа при отсутствии авторского света. |
| Ревью окружения | `environment_review` · Astra / high | Найдены ошибки повторного использования GPU readiness и необязательного визуального контроля. Первые два packed-прогона проверили readbacks и обе камеры. Итоговая проверка заново собирает pack и повторяет packed, loose и editor round trip. |

Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

В работе окружение и реальные GPU-доказательства на World V3.
[Контракт и план проверки](ENVIRONMENT_PLAN.md)

Texture streaming проверен по [плану](TEXTURE_PLAN.md) на авторском срезе.
Масштабируемая общая резидентность геометрии и полный профиль кадра
остаются независимыми остатками.

Исходная Goal остаётся открытой. Для полномасштабной приёмки требуется
согласованный целевой мир с допустимым содержимым. [Предыдущий отчёт](EVIDENCE.md)
