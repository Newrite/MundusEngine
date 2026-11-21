# Индекс локальных источников Mundus Engine

`materials/` и `examples/` остаются локальными каталогами, исключёнными из Git. Этот индекс и JSON-manifest отслеживаются. Не удаляйте локальные источники при настройке ignore.

В переданном архиве от 19.11.2026 проверены 44 навыка, AGENTS.md и 8 материалов. Исходников движка, Cargo workspace, Git metadata и каталога examples/ в архиве нет. Список examples ниже восстановлен по скриншоту пользователя и требует проверки на его машине.

## Как пользоваться

- Начальные пути: `materials/` и `examples/` в исходном корне проекта.
- Игнорируемые каталоги не появляются автоматически в Git worktrees. Координатор сообщает исполнителям реальные доступные абсолютные пути исходного checkout, а не объявляет отсутствующий файл доступным.
- Перед решением соответствующей подсистемы прочитать оригинал, назвать раздел/страницы и записать применимую идею вместе с ограничением. Пересказ в этом индексе не заменяет источник.
- У локальных репозиториев фиксировать фактические remote, commit, лицензию и изученные файлы/символы. Не придумывать revisions по названию каталога.
- Материалы содержат архитектурные примеры конкретных игр/платформ; их размеры блоков, бюджеты и числа потоков не являются лимитами Mundus.

## Материалы

Позиции страниц — 1-based страницы PDF-файла, не обязательно номера слайдов. Для TXT используются строки. SHA-256, атрибуция, точные диапазоны, source findings и предлагаемые применения находятся в [materials-manifest.json](materials-manifest.json).

### 1. Streaming the World of Horizon Zero Dawn

Файл: `materials/Streaming the world of Horizon Zero Dawn.pdf`. Авторы: Jan-Jaap Fahner. Страниц: 107.

Разделы: 5–14 asset graphs and conversion; 15–33 residency, asynchronous loading, prefetch indices; 34–43 streaming strategies; 44–57 pack files and development loading; 96–104 job scheduling.

Что проверить при применении к Mundus:

- Have the cooker emit dependency edges, lookup tables, and compact startup/world indices. Read them before opening payloads and measure startup index bytes and opens. (Источник: 5–14, 28–33.)
- Track I/O, decode, publication and activation separately. Maintain asset residency by stable identity across cells with explicit owners and lifecycle events. (Источник: 15–27.)
- Keep demand policy above asset loading. Use coarse world coverage as a bootstrap option and allow camera, teleport and editor pin requests to use one dependency/residency path. (Источник: 34–43.)

Ограничения: PS4 HDD, GNM memory layout, block sizes, and reported throughput describe one implementation. Modern Windows storage and Bevy/wgpu contracts require experiments. This deck contains no Skyrim format or plugin-limit specification.

### 2. Streaming Sunset Overdrive’s Open World

Файл: `materials/Ruskin_Elan_SunsetOverdriveStreaming.pdf`. Авторы: Elan Ruskin. Страниц: 185.

Разделы: 43–76 zones, scene objects, links and stand-ins; 100–123 development VFS, packages and texture mips; 124–140 runtime initialization and unload costs; 150–166 teleport, boundaries and diagnostic views; 167–181 soak and early scale tests.

Что проверить при применении к Mundus:

- Keep cell/render instance organization independent of stable placed-reference identity and base-record identity. Retain enough identity to resolve editor selection and subsequent behavior promotion. (Источник: 56–74.)
- Expose each VFS lookup independent of backing placement, keep indexed range reads in cooker output, and make mesh and texture requests measurable by bytes read and uploaded. (Источник: 100–123.)
- Cook deterministic fixups and static batches ahead of time. Queue both activation and teardown under a frame-thread budget, with counters for record materialization and render uploads. (Источник: 124–134.)

Ограничения: The Xbox One game’s hex grid, preloaded stand-in footprint, chosen asset duplication and zone sizes are project decisions. The initialization result is a diagnostic lead to validate on Mundus.

### 3. Zen of Streaming: Building and Loading Ghost of Tsushima

Файл: `materials/ghost_streaming_gdc2021.pdf`. Авторы: Adrian Bentley. Страниц: 117.

Разделы: 19–34 scale estimates and production constraints; 36–63 terrain, merge, packs and sparse updates; 68–87 terrain, indirect draws, grass and shadows; 89–104 texture and mesh streaming; 105–110 load timings and conclusions.

Что проверить при применении к Mundus:

- Cache intermediate cooker outputs by input identity. Generate cell spatial data and static render batches ahead of time and report cache hits by stage. Keep saveable/editor identities in the record model. (Источник: 41–49, 55–63.)
- Profile shared grid LOD and compact placement data on the imported terrain. Preserve authored layer and water metadata and demonstrate controllable grass and shadow density on actual terrain. (Источник: 72–76.)
- Define indexed, independently requestable low/high mip and mesh/LOD payload ranges. Verify actual file byte ranges, GPU upload bytes and mip/LOD residency transitions across distance and eviction. (Источник: 89–93, 103–104.)

Ограничения: Console timings, binary layouts, budgets, and terrain precision observations reflect one shipped game. Full-chart profiling and behavior on Mundus require its own route, machine, graphics settings and snapshot.

### 4. Scaling Tools for Millions of Assets for Horizon Forbidden West

Файл: `materials/Scaling+Tools+for_Marcelis_David.pdf`. Авторы: David Marcelis. Страниц: 89.

Разделы: 10–24 shared Asset Indexer and asset browser; 25–32 explicit dependencies, validation and map queries; 36–52 fine-grained conversion and caches; 59–71 metadata extracts and dependency lookup; 75–85 editor, VFS, conversion and streaming cycle.

Что проверить при применении к Mundus:

- Ship a projected metadata index for egui browser and inspector queries, record/placement and asset references, plugin provenance, and cooked status. Make reference/asset/cell selection resolve through shared IDs. (Источник: 10–24.)
- Carry base-record, placement, material and texture links in import/cook products. Expose unresolved edges with source attribution and query inverse links without scanning loose files. (Источник: 25–32.)
- Separate import, conversion and pack stages. Cache results by source/dependency/options/tool/schema identity, use bounded workers, and measure invalidation, throughput and small-file opens. Keep physical pack grouping independent of logical mods. (Источник: 36–50.)

Ограничения: The custom database, Perforce VFS, large GlobalStore and stated throughput address a sizable studio installation. The transferable mechanisms are metadata extraction, explicit dependencies, cache locality and bounded parallel work.

### 5. Terrain Rendering Using GPU-Based Geometry Clipmaps

Файл: `materials/gpugcm.pdf`. Авторы: Arul Asirvatham, Hugues Hoppe. Страниц: 19.

Разделы: 1–3 nested elevation caches and visual continuity; 4–9 elevation textures, reusable grid blocks and culling; 10–13 edge morph and normal blend; 13–17 incremental toroidal updates, residuals and measurements.

Что проверить при применении к Mundus:

- Keep source heights and derived terrain LOD data independently addressable. Compare reusable grids and heightfield tiles against clipmaps on measured Tamriel traversal. (Источник: 1–6.)
- Include terrain tests across native cell and render LOD borders, measuring continuity under camera motion. Preserve border provenance and deterministic shared samples. (Источник: 6–13.)
- Track changed elevation bytes and upload only needed tile/strip data. Perform decompression away from frame work and profile worst-case refresh after large jumps. (Источник: 13–17.)

Ограничения: The example uses elevation data and DX9-era APIs. The technique does not supply Skyrim landscape decode, texture blending, water topology, grass, collision or shadow policies. Preserve authored height values when evaluating lossy or synthesized data.

### 6. GPU-driven instancing

Файл: `materials/GPU-dirven-instancing.txt`. Авторы: Dmytro Pustovoitov. Текстовый материал; точные диапазоны см. manifest.

Разделы: 7–29 streamability, hardware baseline and bindless; 30–126 retained and flattened render items and materials; 127–187 static/dynamic buffers, entity field and indirect pipeline; 188–202 result and future capabilities.

Что проверить при применении к Mundus:

- Cook flat draw-friendly data per mesh/LOD while preserving an authoritative record graph. Keep renderer-specific handles distinct from durable placed record IDs. (Источник: 30–126.)
- Use compact static placement batches with a stable identity/pick mapping. Test editor selection after culling, regrouping, eviction and reload and leave a future dynamic promotion path. (Источник: 127–147.)
- Benchmark CPU submission and GPU work. If dense placements require indirect computation, retain explicit IDs through compaction and verify device features and pipeline grouping. (Источник: 148–185.)

Ограничения: This engineering article provides pipeline pseudocode and qualitative results. The DX12 interface, shader model, and claims about available draw commands need validation on the project’s Bevy/wgpu renderer and required hardware.

### 7. The Visibility Buffer: A Cache-Friendly Approach to Deferred Shading

Файл: `materials/The Visibility Buffer A Cache-Friendly.pdf`. Авторы: Christopher A. Burns, Warren A. Hunt. Страниц: 15.

Разделы: 1–4 bandwidth motivation; 4–8 visibility representation, shading pass, derivatives and worklists; 9–13 results, tradeoffs, tessellation and conclusions.

Что проверить при применении к Mundus:

- Keep mesh, material and instance data identifiable across renderer stages so alternative rendering paths remain possible if profiling confirms a fill or bandwidth bottleneck. (Источник: 1–5.)
- Include per-pass GPU timings, material representation, alpha-mask correctness and sampling/LOD validation when comparing a custom visibility path. (Источник: 5–8.)
- Treat the method as an experiment gated by current Bevy GPU traces. Use comparable dense foliage, structures and terrain captures at the same settings. (Источник: 9–13.)

Ограничения: The study implements DirectX 11 test pipelines with limited transparency/lighting scope. It tests rendering choices and cannot substantiate cooker, startup or streaming claims.

### 8. The filtered and culled Visibility Buffer

Файл: `materials/GDCEU2016-Engel.pdf`. Авторы: Wolfgang Engel. Страниц: 68.

Разделы: 5–22 packed visibility and material use; 23–45 cluster/triangle filtering and indirect compaction; 46–50 shared filtering for main and shadow views; 51–62 test results and design summary; 65 credits.

Что проверить при применении к Mundus:

- Keep durable content IDs distinct from packed render identifiers and track opaque, masked and transparent geometry requirements if a custom renderer becomes justified. (Источник: 9–22.)
- Profile coarse cell, batch and instance culling first. If triangle work dominates, trial conservative mesh clusters with explicit fallback and compare added compute against saved rasterizer time. (Источник: 25–45.)
- Measure main-view and cascade shadow work independently and test multi-view reuse where supported. Preserve per-view visibility rules. (Источник: 46–50.)

Ограничения: This presentation benchmarks a scene and hardware from 2016. Demonstration pack widths and API support depend on the specific renderer. It provides no implementation contract for Bevy or terrain/texture residency.

### 9. The Road to 60 fps in The Witcher 4 Unreal Engine 5 Tech Demo

Файл `materials/The Road to 60 fps in The Witcher 4 Unreal Engine 5.txt`.
368 строк. Доклад Epic Games и CD PROJEKT RED на Unreal Fest Orlando 2025.
[Официальная запись](https://www.youtube.com/watch?v=ji0Hfiswcjo)

- **05:17–12:21, строки 45–100.** Бюджеты зависят от типа сцены. На диаграмме рынка перекрываются игровой кадр N, render N−1 и GPU N−2. В Mundus стоит связывать отдельные Update, Render, GPU и display интервалы с позой и идентификатором кадра. Лес, застройка и открытый обзор проверяются отдельно.
- **12:30–18:54, строки 101–146.** Подготовка запускается параллельно, финализация ждёт только нужные зависимости. В районе 15:14–15:31 авторы обсуждают параллельную трансляцию command lists. Для Mundus сначала измеряем самый длинный encoder finish, ожидание группы задач и submit, с сохранением порядка буферов.
- **19:02–22:45, строки 147–178.** Отдельные дорожки и зависимости объясняют, где действительно перекрывается работа. Вынос прохода в другую очередь оценивается по длительности полного кадра и его хвостам.

- **22:52–37:13, строки 179–296.** Переиспользуемые части растительности, разные представления для видимости и освещения, бюджет обновления объектов. В Mundus это проверка плотности grass batches, ограниченных bounds и допустимых дальних proxy.
- **37:22–46:00, строки 297–368.** Авторы ограничивают качество конкретной дорогой подсистемы, измеряют промежуточное разрешение и разбирают скачки после camera cut. Проверять отдельно тени, размер portal RTT и восстановление depth history при смене пространства.

Ограничения. Это автоматический транскрипт демонстрации на PS5. Цифры и сдвиг стадий относятся к тому сценарию. Применимость к Bevy и wgpu проверяется в исходниках и на маршруте Mundus. [Применение к Mundus](../goals/tamriel/OFFLINE_OPTIMIZATION_REVIEW.md)

### 10. Стриминг мира в Bevy и два транскрипта

Файл `materials/bevy_streaming.txt`, 285 строк. Строки 1–23 описывают
чанки, задачи и точность. Строки 24–123 содержат обзор Bevy 0.17 от
GameFromScratch, строки 124–145 называют внешние проекты. Строки 146–282
содержат учебный пример чанкового рельефа Chris Biscardi, 283–285
относятся к исходникам и заявке big_space. В аудите есть точные
upstream revisions, условия применимости, headless probe и привязка
выброса к одному кадру в шести трассах Mundus.
[Полный аудит](../goals/tamriel/BEVY_STREAMING_AUDIT.md)

## Очерёдность чтения

1. Streaming/runtime: Horizon Zero Dawn → Sunset Overdrive → Ghost of Tsushima → bevy_streaming.txt. Разобрать отдельно выбор спроса, зависимости, I/O, активацию/освобождение, mip/LOD payloads и teleport/startup.
2. Cooker и editor: Scaling Tools for Millions of Assets → соответствующие разделы Horizon. Общие индексы, авторские данные, поиск зависимостей и инкрементальная обработка.
3. Terrain: geometry clipmaps; проверить seams, уровни представления и обновление после brush strokes.
4. Rendering: GPU instancing/selection и два visibility-buffer материала. Сначала измерить обычный Bevy path; для CPU-зависимостей и command lists использовать доклад Unreal Fest, разделы 4–9.

## Локальные reference-репозитории

На машине проекта найдены все 17 исходных каталогов. Фактические Git
revisions, файлы лицензий и проверенные контракты перечислены в
[журнале исследования](RESEARCH.md). Пять дополнительных справочных
checkout для Bevy перечислены в [аудите стриминга](../goals/tamriel/BEVY_STREAMING_AUDIT.md#что-переносимо-из-проектов).
Таблица ниже сохраняет исходную карту.

Следующие каталоги не были доступны внутри переданного архива. Это навигационные подсказки, не заявления о проверенной реализации, версии или лицензии.

| Каталог в examples/ | Для чего исследовать | Известный upstream или способ уточнения |
| --- | --- | --- |
| `flaxengine` | Asset/texture residency, range reads, publication/release, skinned mesh lifecycle | https://github.com/FlaxEngine/FlaxEngine; сверить remote локального checkout |
| `nifly` | NIF structures, geometry, skin/partitions, flags | https://github.com/ousnius/nifly |
| `nifskope` | Проверка NIF, shader flags, transforms и визуального результата | Уточнить remote/ветку локального checkout; существуют разные форки |
| `BodySlide-and-Outfit-Studio` | Skinning, biped partitions, TRI/morphs и NIF extra data | https://github.com/ousnius/BodySlide-and-Outfit-Studio |
| `TES5Edit` | ESM/ESP records, LAND/WATR/GRAS, overrides и независимые dumps | https://github.com/TES5Edit/TES5Edit |
| `Mutagen` | Типизированные plugin records и load-order semantics | Считать remote и версию из локального checkout |
| `AnvilLOD`, `TreeLODGen` | Генерация/представление дальних объектов и растительности | Считать remote; проверить фактическую поддержку Skyrim |
| `SR-Exterior-Cities-Patcher` | Связи exterior/city worldspaces и патчи | Исследовать по необходимости, не применять патч автоматически |
| `ByroRedux`, `mudcrab`, `PGPatcher` | Возможные решения для данных/импорта | Назначение и версии сначала определить по README/исходникам |
| `serde-hkx`, `serde-hkx-enhanced`, `Skyrim-Animation-Studio` | Будущий animation/HKX pipeline | Отложенное направление; не требуется перенос анимационной системы в этом milestone |
| `Skyrim VFX Editor Rust`, `skyrim-community-shaders` | Визуальные материалы/эффекты и проверка интерпретации | Использовать по конкретной задаче; не портировать весь shader stack |

Регистр и пробелы имён сверить на диске. Подтвердить source paths и revisions в этом файле при bootstrap. Игра расположена по пользовательскому пути `S:\SteamLib\steamapps\common\Skyrim AE`; его место — локальная конфигурация импорта.

## Проверка конфигурации Codex

Официальные источники, проверенные при подготовке задания:

- https://learn.chatgpt.com/docs/agent-configuration/subagents — настройки агентов, количество дочерних потоков и приоритет выбора модели/effort.
- https://learn.chatgpt.com/docs/developer-commands — `/goal`, лимит 4 000 символов, `/skills`, CLI flags и resume.
- https://learn.chatgpt.com/docs/prompting — Goal как длительная проверяемая цель.
- https://learn.chatgpt.com/guides/prompting-gpt-6-2-astra — выбор effort и делегирование для GPT-6.2.

Фактическая версия и разрешённые инструменты клиента имеют значение; документация не подтверждает наличие конкретной возможности в каждой установленной сборке.

## Упаковка и произвольный доступ

- [Zstandard Seekable Format](https://github.com/meta/zstd/blob/dev/contrib/seekable_format/README.md): независимые frames и seek table; важен trade-off между размером блока, лишним декодированием, индексом и compression ratio. Это строительный блок, не полная схема игрового VFS/pack.
- [ByroRedux: BSA/BA2 readers](https://github.com/matiaszanolli/ByroRedux/blob/main/docs/engine/archives.md): навигация к реализации исходных Bethesda archives. Сверять BSA v103/104/105 и BA2 отдельно, не переносить особенности BA2 texture chunks на Skyrim BSA. У локального examples/ByroRedux сначала проверить remote/commit.
- [bsa C++ library](https://ryan-rsm-mckenzie.github.io/bsa/): ещё один источник для сопоставления входных архивов; не автоматически выбранный runtime-контейнер.

Выбор собственного runtime pack описан в MUNDUS_GOAL.md, §6.1, и проверяется строкой PACK в приёмке.

## Пространственные порталы и бесшовные интерьеры

- [Bevy: Render to Texture](https://bevy.org/examples/3d-rendering/render-to-texture/) — официальный пример камеры в render target, порядка проходов и RenderLayers. Это исходные возможности для исследования; сам пример не реализует portal streaming или проход между пространствами.
- [Eric Lengyel: Oblique Near-Plane Clipping](https://terathon.com/blog/oblique-clipping.html) — первичный разбор изменения projection matrix для наклонной плоскости отсечения. Пример написан для OpenGL; перед применением проверить координаты, depth range и reversed-Z выбранного Bevy/wgpu. Это один возможный приём, не обязательная реализация.
- [Sebastian Lague: Portals](https://github.com/SebLague/Portals) — авторский Unity-прототип и ссылка на объясняющее видео. Исследовать пространственное преобразование, вид через проём и пересечение как reference; не выдавать за готовый Bevy plugin или доказательство масштабируемого streaming.

Объём первой проверки и границы будущих функций заданы в MUNDUS_GOAL.md, §7.1, и строке PORTAL приёмки. Простое удаление экрана загрузки не доказывает визуальную непрерывность, а постоянно загруженные комнаты не доказывают streaming demand от portal view.
