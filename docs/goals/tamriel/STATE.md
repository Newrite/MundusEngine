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

Кодовый commit `940a034c56129a50841b8f2e10382e94859364d1` прошёл packed,
loose, edited и limited GPU-маршруты World V4 с адресными LOD мешей.
Результаты и команды в [отчёте геометрии](GEOMETRY_EVIDENCE.md).
World V3 на `c854c34` записан в [отчёте окружения](ENVIRONMENT_EVIDENCE.md).
Измерение ограниченного texture budget относится к `63cbd18` и
описано в [отчёте texture streaming](TEXTURE_EVIDENCE.md). Исходный
двусторонний Portal Lab на `28ce900` записан в [первом отчёте](EVIDENCE.md).

| Критерий | Статус | Доказательства и остаток |
| --- | --- | --- |
| GIT | PASS | Baseline `ed577b6571`, локальная ветка `goal/engine-foundation`, pin toolchain, Cargo.lock и [команды запуска](../../../README.md). Материалы, референсы, локальные данные и raw traces исключены. |
| INPUT | BLOCKED | Целевой пакет Skyrim не инвентаризован для импорта. У авторского среза есть SHA-256 исходных records. |
| WORLD | BLOCKED | Полнота существующего Tamriel недоступна для реализации в заданном объёме. Авторский срез содержит два собственных пространства. |
| COOK | OPEN | World V4 cook и repack. Слой редактора пересобрал двор, переиспользовал вторую сцену, обе текстуры и оба меша. Meshopt LOD и cache по базовым записям проверены. Full-world cook и масштабирование worker/batch остаются открытыми. |
| PACK | OPEN | Raw pack V1 и loose через общий VFS. Побайтно совпали 19 пар PNG. Проверены mip/LOD ranges, warm A/B на 4 096 ресурсах, большие offsets и атомарный repack. Cold I/O и целевой corpus остаются открытыми. |
| VISUAL | OPEN | На World V4 подтверждены terrain, вода, трава, тени, PBR-текстуры и видимая смена LOD. Полный exterior остаётся открытым. |
| STREAM | OPEN | Текстуры и меши дедуплицируются между видами. World V4 подтвердил LOD, GPU готовность/освобождение, stale completion, удержание shared coarse, fallback под лимитом и reload. Крупные terrain pages и общие бюджеты полного мира остаются открытыми. |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | Два перехода, позднее удержание и повтор после editor/cook/repack. Главная и portal камеры делят GPU-текстуру и mesh handle. Directional shadow batches проверяются после смены вида. Ограничение один RTT. Телеметрия полной стоимости и смена endpoints в UI остаются открытыми. |
| PERF | BLOCKED | Авторский маршрут 960×600 на `940a034` измерил 16,73–17,39 s и 572,9–574,4 MiB peak working set. Для порога Tamriel нужны допустимый полный вход, большой маршрут, presentation telemetry и plateau. |
| START | BLOCKED | На World V4 первый непустой readback через 3,49–3,66 s от SystemInfo. Подтверждён coarse мешей и отдельный low-budget отказ. Cold caches, coarse terrain coverage и старт целевого мира остаются открытыми. |
| EDITOR | OPEN | Подтверждены pose, aperture, height/smooth/paint и правка одного из двух placements общей базы. Редактор запоминает выбор по ID. GPU после cook показывает ту же запись с изменённой позой. Приёмка целевого мира остаётся открытой. |
| IDENTITY | OPEN | В авторском срезе стабильный base/placement/marker пережил общий opaque bin, LOD, culling, eviction, reload и sparse edit. Компактная подача больших статических групп и picking в плотной сцене остаются открытыми. |
| QUALITY | OPEN | 70 тестов, форматирование, Clippy, независимое ревью и четыре GPU-маршрута прошли на `940a034`. Старый формат и три отрицательных контроля отклонены. Полноразмерные проверки остаются открытыми. |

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
| Рендер окружения | `environment_render` · Astra / high | Интегрированы `047d540`, `b1f73ca` и `a23f7ca`. Water normals, batched grass, готовность directional shadows при смене камеры и очередь теневых команд. Проверены численные крайние случаи. |
| Контрольные кадры окружения | `environment_route` · Sol / high | Интегрированы `93890c3` и `4a5fa36`. Пары фаз воды и теней обязательны для Portal Lab. Добавлен тест отказа при отсутствии авторского света. |
| Ревью окружения | `environment_review` · Astra / high | Исправлены повторное использование GPU readiness, необязательный визуальный контроль, численные крайние случаи воды и расход кандидатов травы вне terrain. Итоговые GPU-проверки и замеры на `c854c34`. |
| Формат мешей и offline LOD | `geometry_payload` · Sol / high | Интегрирован `00f0078`. Meshopt 0.6.2 с vendored meshoptimizer 0.25, адресация и декодер, два оригинальных assets. |
| Базы и World V4 | `geometry_world` · Sol / high | Интегрирован `f1ce4cc`. Base/placement, метаданные происхождения, строгое обновление формата и cache по зависимостям сцены. |
| Резидентность мешей | `geometry_runtime` · Astra / high | Интегрированы `d463b65`, `eab812f`, `351b899`. Coarse, detail, лимит буфера устройства, общий GPU-меш и автоматический batching. |
| Editor и маршрут геометрии | `geometry_proof` · Sol / high | Интегрированы `cc29499`, `4d23063`, `4a4e3d4`. Выбор по комнате, sparse edit одного placement, culling, LOD и наблюдение opaque bin. |
| Воспроизводимый VFS range probe | `geometry_range_probe` · Sol / medium | Интегрирован `cdd3ceb`. 4 096 ресурсов, 768 MiB, 12 измерений warm packed/loose, incremental repack. [Протокол](../../../crates/mundus-vfs/README.md) |
| Ревью геометрии | `geometry_review` · Astra / high | Сверены все исходные размещения и четыре диапазона мешей. Исправлены fallback, handoff без сброса готовности портала, обязательный low-budget отказ, метаданные примитивов и предел устройства. |
| Формат и границы terrain | `terrain_pages` · Sol / high | Интегрированы `af79bc0` и `862e9ed`. 256 форм страниц, общий периметр и halo нормалей. |
| World V5 и cook | `terrain_cook` · Sol / high | Интегрирован `2158899`. Раздельные records, cache по странице и cooked loose snapshot. |
| Terrain GPU streaming | `terrain_runtime` · Astra / high | Интегрированы `725fac1` и `9343f61`. Coarse readiness, fine jobs, budget fallback, отмена и трава по резидентной точной поверхности. |
| Граница и редактор | `terrain_proof` · Sol / high | Интегрирован `f75b8f6`. Сетка 49×33, правка кистью и три GPU состояния terrain. Packed preflight прошёл. |
| Масштабирование terrain cook | `terrain_scale` · Sol / medium | Интегрирован `b4b9d7f`. Измерены наборы 1 024 и 4 096 страниц, общий край в обоих LOD и sparse repack. |
| Ревью terrain | `terrain_review` · Astra / high | Независимо перепроверены 256 форм и исходный двор. Исправлены ожидание coarse readback, повторная работа при неподвижной камере и authoring accounting. Бесшовная передача terrain при правке живого редактора остаётся отдельной задачей. |

Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

В работе адресуемые terrain pages и LOD с ранним coarse покрытием,
согласованными границами и сохранением brush edits. [План terrain](TERRAIN_PLAN.md)
Компактные static instance batches и отдельные измерения presentation
time, стоимости портала и длительной памяти остаются открытыми.

Исходная Goal остаётся открытой. Для полномасштабной приёмки требуется
согласованный целевой мир с допустимым содержимым. [Предыдущий отчёт](EVIDENCE.md)
