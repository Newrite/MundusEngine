# Что установлено по текущему Mundus

Аудит от 23 ноября 2026 года. Проверены приватный GitHub `Newrite/MundusEngine`, `main` **ce24733baeac026934d1059a3d538e6c616e4ed1**, опубликованные ветки и два предоставленных архива. Это чтение исходников/истории и независимый пересчёт сохранённых данных. Новых Windows/RTX native запусков здесь не выполнялось; текущая сборка движка не компилировалась. Рекомендации по интеграции не означают, что какие-либо merge уже сделаны.

## Главный вывод

Работа с тенями нуждается в изменении стоимости дальнего представления и подготовки/отправки, а GI и отражения — ещё и в доказательстве полезного результата. Одновременно часть инфраструктуры уже пригодна для переиспользования: Bevy CSM/contact/VBAO, локальные форки, аппаратные ray queries, VFS/terrain ownership, подготовленные эксперименты. Переписывать всё с нуля на основании этих данных не требуется.

Новый goal ограничивает **стоимость пакета теней/света/GI/reflections/fog/AO**, а не требует исправить FPS всей сцены. Числа бюджетов — предлагаемый контракт для реализации; они не являются уже достигнутыми значениями.

## 1. Что действительно показала последняя C3-оптимизация

Фиксированный кадр A/B на `1a8ffc6` независимо проверен по бинарному D32 и caster dump:

- Все **4 194 304 слова D32 совпали**, SHA-256 обоих файлов `15e39f0c9033ae06dd9c728ad05fc195dfe7d50cdbab6ae6179fe2f2a4f1e140`.
- Совпадает мультимножество **45 042 caster entries**, в том числе фактические source/effective mesh и multiplicities.
- Количество draws одинаковое: **32 964**, из них paired — **3 820**.
- Физические pipeline bindings в этом кадре: **7 645 → 7**.

Это хорошее доказательство binding-only преобразования на таком входе. Но **оба режима уже используют paired L1 геометрию дубовой кроны**. Здесь нет прямого доказательства, что paired geometry вместе с новой привязкой быстрее исходного пути без paired indices. Движение, смена LOD и другие виды тоже требуют отдельной проверки.

| Метрика p95 | Контроль | Оптимизация | Что это означает |
| --- | ---: | ---: | --- |
| CPU graph submit, ordinary A→B | 18,6171 мс | 14,4502 мс | Измеренный wall interval; не exclusive CPU busy |
| CPU graph submit, обратный порядок B→A | 17,6680 мс | 15,0629 мс | Положительный знак сохранился в обратном порядке |
| C3 GPU, отдельная tagged серия | 12,315648 мс | 11,894784 мс | Прямой выигрыш прохода ≈0,421 мс, около 3,4% |
| C0–C3, p95 покадрового объединения | 18,169856 мс | 17,511424 мс | Все основные directional каскады всё ещё дороги |

CPU/GPU/display интервалы из разных серий не складываются в одну «сэкономленную миллисекунду кадра». В fixed доказательстве нет снижения draw count; само по себе уменьшение pipeline bindings не решает весь GPU workload.

Источники: `evidence/performance/c3_proof_recomputed.json`, `c3_engine_metrics_recomputed.csv`, `c3_tagged_subsystem_summaries.json`; [исходный актуальный отчёт C3](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11165-L11218).

## 2. Главный пробел измерений

Во всех проверенных кадрах tagged B пять `lightprobe_*` проходов находятся **вне begin/end текущего GPU Graph**. Их union p95 — **0,650240 мс**. Поэтому «весь GPU-граф» из этих CSV не равен всей GPU работе кадра или освещения.

Код объясняет это: environment-map downsampling/filtering ставятся в Render schedule до graph render, тогда как aggregate timer начинает запись позже. RTGI имеет собственные AS и trace timestamps, но `trace_us` охватывает только compute tracing; явного доказанного общего покрытия всех его submissions aggregate timer тоже нет.

Практический вывод: прежде чем принимать бюджет, нужен frame/submission-linked ledger всех эффектов. Иначе можно получить «GI занимает 300 мкс», не посчитав AS, uploads, ожидание, фильтрацию и применение результата.

Источники: `evidence/performance/c3_tagged_subsystem_summaries.json`; [ordering environment-map jobs](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/light_probe/generate.rs#L145-L155); [aggregate timing](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/render/gpu_frame_timing.rs#L243-L252); [RTGI timers](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/gpu.rs#L461-L549).

## 3. Насколько сцена тяжёлая; ствол и крона

Scene receipt описывает heightfield **10,24 × 10,24 км**, сушу около **80,3 км²**, 235 000 деревьев, 4 011 кустов, 10 087 камней и 10 крупных выступов. 249 108 логических объектов превращаются в 484 108 mesh placements из-за отдельных trunk/crown; 12 270 grass patches учитываются отдельно. Это количество **во всём записанном мире**, а не столько видимых entities/draws в каждом кадре. Packed payload в приложении отсутствует, поэтому полный scene count подтверждается receipt и приложенным выводом probe, а не новым чтением всего pack в этом аудите.

Фактический C3 proof показывает более полезную нагрузку: 32 881 direct rigid записи, представляющие 374 181 instance references; **88 596 784 effective indexed triangles против 253 866 206 source**. Это счётчики входной геометрии до clipping, только измеренного direct-static пути; их нельзя называть количеством реально закрашенных треугольников или полной суммой всех custom/batchable draws. Есть ещё 83 batchable bins. Дальний bound — 5 800 м, texel size около 6,076 м.

**Само разделение ствола и кроны нормально.** Оно позволяет держать opaque и alpha-tested материалы раздельно, использовать разные LOD/shadow policies и не отправлять непрозрачный ствол через весь leaf-alpha путь. Один mesh asset с двумя submeshes часто всё равно требует двух material draws. Логическую сущность дерева удобно хранить одной записью с частями; физические draw instances группировать независимо.

Оптимизировать нужно видимые/теневые группы, bounds, spatial partition, LOD/proxies, передачу и реальную геометрию на проход. Слияние всех деревьев в один огромный mesh ухудшит отсечение и обновления; два placements сами по себе не объясняют десятки миллисекунд. Плотный вид лесной долины — полезный stress case, но для качества ещё нужны наземные, городские, интерьерные, водные и thin-geometry сцены. Не делаем вывод «такой мир слишком большой» из общего числа объектов.

Источники: `evidence/scene-counts.json`, `evidence/placement-pages-verify.txt`, `evidence/performance/c3_proof_recomputed.json`; [partition static groups](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/stream/batches.rs); [C3 error-bounded mesh selection](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/render/shadow_lod.rs).

## 4. GI: аппаратный, но ещё ограниченный

В main используется настоящий GPU ray query: `enable wgpu_ray_query`, BLAS/TLAS и compute WGSL. Это не CPU tracer, замаскированный названием RTGI. Однако возможности существенно уже, чем может звучать «готовый RTGI»:

| Область | Фактическая база | Что проверить/довести |
| --- | --- | --- |
| Освещение | Один diffuse bounce от authored солнца; первичный miss — unknown | Явная матрица поддержанных sky/local/emissive вкладов; IBL fallback не считать traced sky GI |
| Alpha foliage | В paged assembly geometry с unknown tag в OPAQUE BLAS; другие admissions могут её отклонять | Реальные alpha holes, cutoff/mips/two-sided semantics для RT visibility |
| Текстурированные donors | Общий материал может затенять солнце, но давать unknown bounce; один opted-in opaque material использует raster texture | Убрать одноконтентное ограничение для целевых материалов, сохраняя bounded residency |
| Terrain | Восстановление подтверждённой raster page/tile со stitching | Сохранить ownership при edits и смене LOD |
| Skin/grass/water | Не полная транспортная геометрия; используются отказы/unknown regions | Явные supported cases и корректные fallback/coverage |
| Поле | Six-lobe RGBA+coverage, trilinear и N² weights | Leakage, visibility-aware interpolation или иной доказанный способ защиты |
| Польза кадру | Completed/published/bound — разные состояния | Receiver внутри текущего поля и ожидаемый linear HDR вклад в движении |

В экспериментальном combined отчёте есть 41 black-inside и 20 lit-outside binding. Это не означает, что «аппаратный RT не работает»; это означает, что выполнение трассировки и доставка пригодного света видимому получателю пока не совпали в достаточной степени.

`gpu_budget_us=300` — оценка для выбора размера следующей probe compute партии, не ограничение всего GI. `build_budget_us=600` — CPU slice с проверками после отдельных операций, не гарантированный GPU build предел. Несколько рабочих наборов имеют независимые ограничения по 16 MiB; это тоже не измеренный полный лимит VRAM GI.

Источники: [integrator](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/trace.wgsl), [scene assembly](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/scene.rs), [compute batches](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/rtgi/gpu/batches.rs); подробный разбор — `appendices/GI_REFLECTIONS_SOURCE_AUDIT_EN.md` с точными source refs.

## 5. Отражения и волюметрики

В main вода использует wave normals, depth-dependent color/opacity и PBR/environment lighting. Sky cubemap от Atmosphere не является capture соседнего леса или здания. Ветку planar comparison надо довести до реального runtime view, publication и fallback; в последнем состоянии 18 native image comparisons ещё не закрыты. Проверка shader parsing сама по себе не доказывает правильное отражение на воде.

Предлагаемая база соответствует запросу: **SSR + planar для подходящих поверхностей + local/dynamic cubemap fallback**. SSR требует подходящих receiving/material/depth данных; добавление camera component не гарантирует его работу на текущей transparent forward-water. Planar — дополнительный render view со своим demand и стоимостью; разрешение вполовину не делает бесплатной подготовку десятков тысяч draws. Cubemap требует coherent capture/filter/generation; можно переиспользовать Bevy filtering/probe machinery.

В main подключаются atmosphere/aerial perspective, но активации настоящих `VolumetricFog`/`FogVolume`/`VolumetricLight` в проверенном viewer нет. Vendored fog shader поддерживает directional и point/spot, хотя часть prose устарела. Он берёт видимость из raster shadow maps. RTGI sun rays и terrain horizon certificate — отдельные механизмы, не универсальная уже готовая служба visibility для fog.

Следовательно, задача — согласовать эти пути по данным, областям coverage, качеству и бюджету. Поле irradiance нельзя напрямую использовать как shadow visibility от конкретного источника для поверхности или точки в воздухе.

Источники: [water construction](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/environment.rs), [water fragment](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_water/src/shaders/water_fragment.wesl), [main view](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/crates/mundus-viewer/src/render.rs), [fog shader](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/volumetric_fog/volumetric_fog.wesl).

## 6. AO: стартовать с VBAO

Проверенный shader прямо называется Visibility Bitmask Ambient Occlusion, основан на исследованиях visibility bitmask и XeGTAO. В компоненте есть quality, radius, thickness и custom sample counts. Поэтому первый кандидат — интеграция/замер **имеющейся VBAO**, без предварительного порта стороннего AO. Это ещё не доказательство, что конкретный preset уже укладывается в предлагаемые 0,45 мс.

Если VBAO не удовлетворяет quality/budget, в пакете есть XeGTAO и CACAO для осмысленного сравнения. XeGTAO upstream архивирован; форк допустим, но HLSL/D3D пример не является готовым Rust/Bevy plug-in. CACAO тоже требует интеграции. HBAO не нужно выбирать по одному знакомому названию.

AO — короткая local occlusion непрямого света; contact shadows — visibility конкретного источника. Проверять их вместе с GI, отдельно от художественного усиления контраста. Увеличенный radius/strength не исправляет отсутствующее мировое shadow coverage.

Источники: [vendored SSAO shader](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/ssao/ssao.wesl), [настройки](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/vendor/bevy_pbr/src/ssao/mod.rs), [primary VBAO research](https://cdrinmatane.github.io/posts/ssaovb-code/), [XeGTAO](https://github.com/GameTechDev/XeGTAO).

## 7. Как оценивать действия прежнего агента

Нельзя честно заключить «все оптимизации бесполезны» или «агент зря держит все ветки». Исходные CPU/GPU квантили C3 и CPU-candidate matrices воспроизвелись; отрицательное решение по alpha-mask и осторожность по общему pregraph эффекту разумны. При этом есть конкретные завершённые opt-in части, которые стоит интегрировать без требования исправить весь кадр. Для этого нужен конечный список проверок, а не бесконечное возвращение к общему performance target.

См. `BRANCH_REVIEW_RU.md`: 19 retained refs уже интегрированы эквивалентными патчами; 10 реальных экспериментальных refs разделяют общие stacks. Старое замечание о сломанной регистрации draw type в промежуточном C3 prototype не относится к последнему `1a8ffc6`. GI useful-receiver и native planar correctness, напротив, остаются реальными незакрытыми требованиями.

## Ограничения доказательств

Проверены SHA-256 всех **257 записей** двух манифестов; совпадение полное. В архивах 260 файлов: performance README/MANIFEST и coastal MANIFEST не перечислены в manifest entries. Raw C3 A/B, engine CSV, tagged passes и CPU cuts перепроверены. Для точного воспроизведения некоторых PresentMon окон и полного traversal spatial join отсутствуют anchors/reducers/raw route данные; эти выводы помечены в полном performance appendix. Часть старых визуальных количественных заявлений представлена receipts без исходных пар изображений.

Полный русский performance разбор: `appendices/PERFORMANCE_AUDIT_RU.md`. Полные источниковые приложения: `appendices/GI_REFLECTIONS_SOURCE_AUDIT_EN.md`, `appendices/BRANCH_SOURCE_AUDIT_EN.md`. Новые бюджеты и выбор будущего алгоритма — инженерное предложение поверх этих фактов, не результат ещё не выполненного эксперимента.
