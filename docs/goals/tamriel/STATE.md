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

Кодовый commit `1ab55ebec0e39d36dc0eb869fc3b5487c9c500e1` прошёл два
live-editor и пять обычных GPU-маршрутов. Общая граница обновилась за одно
обновление после готовности GPU, а при тесном бюджете осталась видимой.
Контрольные кадры live редактора совпали с видом из исходного pack и
из repack после сохранения и перезапуска. [Доказательства live edit](TERRAIN_EDIT_EVIDENCE.md)
Coarse startup на `98c4ef1` и замеры cooker на 4 096 страницах описаны
в [отчёте terrain](TERRAIN_EVIDENCE.md).
World V4 на `940a034` записан в [отчёте геометрии](GEOMETRY_EVIDENCE.md).
World V3 на `c854c34` записан в [отчёте окружения](ENVIRONMENT_EVIDENCE.md).
Измерение ограниченного texture budget относится к `63cbd18` и
описано в [отчёте texture streaming](TEXTURE_EVIDENCE.md). Исходный
двусторонний Portal Lab на `28ce900` записан в [первом отчёте](EVIDENCE.md).

| Критерий | Статус | Доказательства и остаток |
| --- | --- | --- |
| GIT | PASS | Baseline `ed577b6571`, локальная ветка `goal/engine-foundation`, pin toolchain, Cargo.lock и [команды запуска](../../../README.md). Материалы, референсы, локальные данные и raw traces исключены. |
| INPUT | BLOCKED | Целевой пакет Skyrim не инвентаризован для импорта. У авторского среза есть SHA-256 исходных records. |
| WORLD | BLOCKED | Полнота существующего Tamriel недоступна для реализации в заданном объёме. Авторский срез содержит два собственных пространства. |
| COOK | OPEN | Правка живого редактора обновила 4/12 LOD, сохранила оба scene products и записала 13 032 B. Такой же объём правки стыка измерен на оригинальном корпусе 4 096 страниц. Full-world cook и масштабирование рабочих потоков остаются открытыми. |
| PACK | OPEN | Raw pack V1 и cooked loose через общий VFS. Все 22 PNG также совпали с authoring. Проверены mip/LOD ranges, terrain page reads, warm A/B на 4 096 ресурсах, большие offsets и атомарный repack. Cold I/O и целевой corpus остаются открытыми. |
| VISUAL | OPEN | На World V5 подтверждены coarse и fine terrain, их общий край, вода, трава, тени и PBR-текстуры. Полный exterior остаётся открытым. |
| STREAM | OPEN | Terrain, mesh и textures подтверждают GPU готовность и освобождение, fallback под лимитом и повторную подгрузку. Live edit подтверждает удержание старой группы, отмену устаревшего задания и одну совместную замену. Покрытие большого пространства в полёте остаётся открытым. |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | Два перехода, позднее удержание и повтор после editor/cook/repack. Главная и portal камеры делят GPU-текстуру и mesh handle. Directional shadow batches проверяются после смены вида. Ограничение один RTT. Телеметрия полной стоимости и смена endpoints в UI остаются открытыми. |
| PERF | BLOCKED | Авторский маршрут 960×600 на `98c4ef1` занял 18,33–19,59 s и достиг 561,9–580,1 MiB peak working set. Для порога Tamriel нужны допустимый полный вход, большой маршрут, presentation telemetry и plateau. |
| START | BLOCKED | В Portal Lab coarse готов через 2,14–2,39 s по часам маршрута. Инструментированный coarse-only readback получен через 2,41–2,45 s. Cold caches и готовое покрытие целевого мира остаются открытыми. |
| EDITOR | OPEN | Виджеты сохраняют pose, aperture, height/smooth/paint. Скриптовый live route подтвердил brush/undo/redo, атомарную GPU замену без исчезновения покрытия и save под тесным бюджетом. После repack обе копии стыка и matched readback проверены. Приёмка целевого мира остаётся открытой. |
| IDENTITY | OPEN | В авторском срезе стабильный base/placement/marker пережил общий opaque bin, LOD, culling, eviction, reload и sparse edit. Компактная подача больших статических групп и picking в плотной сцене остаются открытыми. |
| QUALITY | OPEN | 89 тестов, форматирование, Clippy, два live и пять обычных GPU-маршрутов прошли на `1ab55eb`. Отрицательные контроли отклоняют частичную замену стыка и потерю готовности. Полноразмерные проверки остаются открытыми. |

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
| Эффект правки и snapshot страницы | `terrain_edit_world` · Sol / high | Интегрирован `1c78f2f`. Уведомления undo/redo, exact halo и до 361 образца на snapshot. |
| Атомарная смена terrain на GPU | `terrain_edit_runtime` · Astra / high | Интегрирован `e0d313d`. Старые bindings, dirty набор, поколения и временный бюджет. |
| Маршрут live editor | `terrain_edit_proof` · Sol / high | Интегрированы `5caeed9`, `53898cd`. Предварительные прогоны подтвердили rapid edits, одну замену стыка и сохранение под лимитом. |
| Ревью live editor | `terrain_edit_review` · Astra / high | Исправлены взаимная блокировка первой загрузки и race при повторном admission. Добавлены проверки пикселей отдельной области сада. |

Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

Следующая независимая работа — ограниченный по кадру выбор coarse и fine
покрытия при движении по большому пространству с повторным обходом.
Первичная публикация terrain в редакторе ещё пропорциональна размеру
загруженной комнаты. Компактные static instance batches, presentation
time, стоимость портала и длительная память остаются открытыми.
[План live edit](TERRAIN_EDIT_PLAN.md)

Исходная Goal остаётся открытой. Для полномасштабной приёмки требуется
согласованный целевой мир с допустимым содержимым. [Предыдущий отчёт](EVIDENCE.md)

Начата реализация по [плану terrain coverage](TERRAIN_COVERAGE_PLAN.md).
Параллельные назначения разделяют runtime residency и измеряемый flight route.
