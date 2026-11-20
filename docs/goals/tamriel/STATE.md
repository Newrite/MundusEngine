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

`59ec9fa2936a4dd54c1b7f6419a23fd7b29a260d` подтвердил дальний
terrain V6 в течение 308 с. После первого GPU-среза валидатор
проверил владение всеми 4096 участками на 23 859 кадрах. На шести
readback-файлах отсутствуют фоновые отверстия. Сохранены данные
парного теста времени кадра, памяти и Portal Lab round trip.
[Отчёт дальнего LOD](TERRAIN_OVERVIEW_EVIDENCE.md)

Viewer принимает [конфиг JSON](../../../config/viewer.json). Tracy
включается отдельно и проверен живыми захватами. PresentMon измеряет
показ в обычной сборке. [Отчёт профилирования](PROFILING_EVIDENCE.md)

`3a47e7906fef43c985908f80c936c5e868185a27` прошёл 308 с измеряемого
pack-обхода при 3440×1440. Новый viewer удерживает локальное покрытие
в большом пространстве. Подтверждены 310 повторно загруженных координат,
жёсткий бюджет в 46 560 B и повторный editor/cook round trip. Для
процесса записаны RAM, WDDM dedicated/shared и фактические интервалы
показа PresentMon. [Отчёт потокового покрытия](TERRAIN_COVERAGE_EVIDENCE.md)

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
| INPUT | BLOCKED | Для локальной 1.6.1170.0 зафиксированы версии, SHA-256 и MAST всех десяти plugins, порядок пяти базовых masters и версии 24 BSA. Полное разрешение worldspaces и override-состояний остаётся открытым. [Инвентаризация заголовков](INPUT_INVENTORY.md) |
| WORLD | BLOCKED | Полнота существующего Tamriel недоступна для реализации в заданном объёме. Авторский срез содержит два собственных пространства. |
| COOK | OPEN | V6 release `5ed3795` собрал 8192 базовых и 1365 дальних payload за 23,597 с. Правка на 14 518 семплах перестроила 164 базовых и 43 overview продукта. Повтор записал 0 B. Целевой full-world cook открыт. |
| PACK | OPEN | Raw pack V1 через общий VFS. На `e39e8d7` все 9 657 ключей (193 453 324 B) совпали в pack и cooked loose. В обоих порядках на 200k совпали полный стартовый PNG и оба PNG у горизонта. Pack прочитал на 29,26% больше VFS payload bytes для ровно тех же 96 стартовых mip. Ранее `5ed3795` подтвердил repack после массовой правки. Cold I/O и полный целевой corpus открыты. [Pack/loose](PACK_LOOSE_RUNTIME_EVIDENCE.md) |
| VISUAL | OPEN | V6 заменил границу ближнего окна полным дальним покрытием на исходной сетке. Во всех шести midpoint readbacks 0 фоновых пикселей внутри проекции. Portal Lab повторно подтвердил воду, траву, PBR и тени. Полный exterior открыт. |
| STREAM | OPEN | `41f61aa8` прошёл 315,122 с подтверждённого движения за 6 кругов на 200k, 0 holds, 58 terrain columns на каждом плече. Near/far release и reload подтверждены на каждом круге. Native Tracy `31006b4` на одном круге дал CPU streaming p95/p99 0,427/0,499 мс с точными PNG и residency. Полный целевой exterior открыт. [Шесть кругов](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md) · [CPU](PLACEMENT_BVH_LAYOUT_EVIDENCE.md#нативный-контроль-стриминга) |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | `bd1826f` на 0/64 MiB повторил обе стороны, 22 исходных PNG и 22 exact main/portal mip states, RTT, тени и выгрузку/загрузку. V7 B.x +0,125 м пережил редактор и repack, все 22 edited PNG совпали в pack и loose. Физическая память и отдельная работа камер остаются открытыми. [Проверка](PLACEMENT_BVH_LAYOUT_EVIDENCE.md) · [Стоимость](PORTAL_COST_EVIDENCE.md) |
| PERF | BLOCKED | `41f61aa8` дал p95/p99 таймера приложения 17,471/18,145 мс в подтверждённом движении. WDDM и логические резервы совпали на кругах 4–6. Медиана working set 690,832→693,234 МиБ. Более ранний `2a12e1d` дал GPU RenderGraph p95 3,927 мс на Vulkan и 5,196 мс на DX12. Порог frame-critical streaming, plateau RAM и фактический показ открыты. Счётчик Rust подтвердил +0,717/+0,989 МиБ в совпадающих поздних окнах. [Память](ROUTE_HEAP_EVIDENCE.md) · [Bind groups](SKINNED_BIND_GROUP_EVIDENCE.md) · [FIFO/Immediate](VULKAN_PRESENT_MODE_EVIDENCE.md) · [Замеры](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md) · [GPU](GPU_RENDER_TIMING_EVIDENCE.md) · [Показ](NATIVE_PRESENTATION_EVIDENCE.md) |
| START | BLOCKED | `41f61aa8` на 3440/200k: первая сессия новой staged копии и повтор после чтения. Верхние границы process-to-full PNG 4,636 и 4,467 с, интервалы пересекаются. Полная геометрия и те же точные 96 target mips. Состояние OS/device/shader caches, cold I/O и целевой corpus открыты. [Готовность](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md) · [Pack/loose](PACK_LOOSE_RUNTIME_EVIDENCE.md) |
| EDITOR | OPEN | `41f61aa8` подтвердил реальный выбор, move/Undo/Redo, Height/Smooth/Paint через seam, Save, независимый процесс editor reopen и incremental cook. Packed runtime сохранил pose/base/Inspectable, ROI совпал. Повтор cook записал 0 B. Полный целевой мир открыт. [Round trip](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md) |
| IDENTITY | OPEN | В авторском срезе стабильный base/placement/marker пережил общий opaque bin, LOD, culling, eviction, reload и sparse edit. Компактная подача больших статических групп и picking в плотной сцене остаются открытыми. |
| QUALITY | OPEN | `bd1826f` прошёл 171 workspace тест, fmt, строгий ordinary/Tracy Clippy, обе locked release, 2×2 exact replay на 5k/200k, независимое ревью, реальный horizon/Tracy, Portal Lab и editor/cook. Полный целевой набор открыт. [Интеграция](PLACEMENT_BVH_LAYOUT_EVIDENCE.md) |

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
| Локальное terrain coverage | `terrain_coverage` · Astra / high | Интегрированы `5e657f9` и `3a47e79`. Sparse draw map, guards, точный бюджет и обработка края, stale jobs и portal exit. |
| Измеряемый полёт viewer | `terrain_flight` · Sol / high | Интегрирован `5d95ae0`. Общий Motion, readback и независимый валидатор, повторные пролёты и интервалы показа. |
| Ревью terrain coverage | `terrain_coverage_review` · Astra / high | Найдены и перепроверены точные случаи 12/14 страниц, разные mapped RTT и exit, узкий край, float32 шаг. Корневой агент выполнил GPU-замеры и повторы Portal Lab. |
| Конфиг viewer | `viewer_config` · Sol / high | `ab8ab9c`. Строгий JSON, CLI приоритет, параметры окна и три базовых бюджета. |
| Tracy | `streaming_tracy` · Astra / high | `2549908`, `ddbd1a7`, `a3ecfb2`. 17 зон подтверждены живым захватом. Корневой агент исправил повторную регистрацию диагностики в `9a034e9`. |
| Геометрия overview | `terrain_tiles` · Astra / high | `8e1f174`, `df9db4a`. Канонический codec, 16 384 варианта контура и точные общие края. |
| Планировщик cover | `terrain_cover` · Sol / high | `cfd6ea1`. Независимая bitmap-проверка полного покрытия и 2:1. Ревью tile codec прошло. |
| V6 cooker | `terrain_overview_cook` · Sol / high | `fc6fb91`, `65f7188`. Адресуемые продукты, раздельный кэш, pack/loose и отказ V5. |
| Runtime overview | `terrain_overview_runtime` · Astra / high | `0a1de63`, `59ec9fa`. GPU cut, ledger, точные владельцы и guard смены камеры. Независимое ревью `terrain_tiles` выявило случаи stale и f32 bounds. |
| Доказательство overview | `terrain_overview_proof` · Sol / high | `a8145d3`. Восстановление владения по телеметрии, парные readbacks, семь контрольных сценариев. |


Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

Авторские сцены открываются по требованию через общий Stream.
[Проверка editor и cook](AUTHORING_RESIDENCY_EVIDENCE.md) выполнена
на `6c7b917` и принята в `a0014f7`. Первый нагрузочный exterior
показал рост CPU-времени с количеством размещений. [Трасса Tracy](EXTERIOR_STRESS_EVIDENCE.md)
указала на обходы texture и geometry. `80a9d4f` объединил спрос и
добавил пространственный индекс. [Текущая проверка](PLACEMENT_RUNTIME_EVIDENCE.md).
Остаются количество ECS-сущностей, подробный per-placement logging,
cold I/O и смена концов связи портала в UI.

Исходная Goal остаётся открытой. Для полномасштабной приёмки требуется
согласованный целевой мир с допустимым содержимым.

[Парный release-замер](FRAME_PACING_EVIDENCE.md) сохранён для
`a7d42fe`. В длинной паре валидатор подтвердил по 308,037 с
движения и 36 485 показов в измеряемом окне. При включённом
overview владение всеми 4096 участками подтверждено на 36 966
кадрах. Пик рабочего набора 525,35 MiB, 0 фоновых пикселей в шести
midpoint readback. Исторические трассы со скачком фокуса не содержат.

`grass_patch_index` · Sol / high интегрирован в `5e9d395`.
[Пространственный индекс травы](GRASS_INDEX_EVIDENCE.md) прошёл
нативные сравнения и GPU round trip. Разрежённая страница 285,40 →
0,713 мкс. Искусственная ненасыщенная плотная выборка 448,76 →
650,68 мкс. Эта нагрузка остаётся открытой для оптимизации.

Потоковый editor `5ed3795` прошёл GPU-проверку большого
корпуса и Portal Lab. `terrain_overview_runtime` · Astra / high
вёл снимки, общую транзакцию и GPU аренды в
`.worktrees/terrain-overview-runtime`. `terrain_sample_deltas` ·
Sol / high вёл `EditorChange` в `.worktrees/terrain-edit-world`.
`large_editor_proof` · Sol / high вёл маршрут и проверку в
`.worktrees/terrain-overview-proof`. `terrain_tiles` · Astra / high
нашёл числовое сравнение signed zero и раннее settled.
Оба исправления повторно проверены. Интеграция и артефакты лежат в
`.worktrees/frame-pacing-analysis` и `artifacts/large-terrain-transaction`.
Для GPU кадров узкая центральная полоска oracle заменена проекцией
внутренней области кисти. Удержание по near после движения допускает
штатное перепланирование при нулевом резерве транзакции.

Обычный release `5ed3795` выполнил 308,075 с при 3440×1440.
Владелец `release_flight` · Sol / high. Полнота среза, startup,
PresentMon и память подтверждены на том же бинаре, что и большой
editor round trip. Измерено изменение интервалов после потери
foreground. Численный кадр и полнота Tamriel остаются открытыми.

Резидентность авторинга начата от `67dd38c`. Контракты интерфейсов,
Save и измерения записаны в [плане](AUTHORING_RESIDENCY_PLAN.md).
`authoring_residency_world` · Astra / high ведёт sparse journal и
VFS decode в `.worktrees/terrain-edit-world`.
`terrain_overview_runtime` · Astra / high ведёт интеграцию в Stream
в `.worktrees/terrain-overview-runtime`.
`authoring_residency_corpus` · Sol / high ведёт исходные корпуса в
`.worktrees/terrain-scale`. `authoring_residency_proof` · Sol / high
ведёт последовательный сценарий в `.worktrees/terrain-overview-proof`.
`release_flight` · Sol / high готовит A/B на известном eager release
`5ed3795` и будущем кандидате. Измерения идут последовательно,
после генерации данных и выпуска сборок.

В интеграции `839df8a` собраны индексное открытие, admission сцен
через Stream и GPU-маршрут. Исходные корпуса `c4e53c5` содержат 8 и
128 комнат. Сумма файлов сцен 13 502 006 и 282 128 800 B. Сводка
eager release `5ed3795` лежит в `artifacts/authoring-residency/baseline`.
Время от создания процесса до первого подтверждения GPU 1462,839 и
1668,516 мс для 8 комнат, 2397,937 и 2403,879 мс для 128. Кэш прогрет
предварительным хешированием файлов. Кандидат пока не измерен.

Независимое ревью `terrain_tiles` нашло две проблемы Save. Ошибка
на второй комнате оставляла первую проверенной, а одновременное
чтение Save и Stream могло держать две полных временных сцены.
`authoring_residency_world` исправляет транзакцию sparse state.
`terrain_overview_runtime` ставит Save в очередь до завершения
фоновой заявки и исправляет выявленную ошибку контракта CLI.
`authoring_residency_proof` проводит предварительный GPU round trip
на 8 комнатах из текущей debug сборки. Итоговый GPU round trip и A/B
выполняются после обеих поправок в `.worktrees/frame-pacing-analysis`.

Стартовал [оригинальный нагрузочный exterior](EXTERIOR_STRESS_PLAN.md)
для быстрых итераций по рендеру и потоковой загрузке. Один terrain
1025×1025 с шагом 2 м, вода, солнце, трава и 96 процедурных текстур
общие для контролей с 5 000 и 200 000 размещений. `authoring_residency_corpus`
генерирует обе версии в `.worktrees/terrain-scale`. `release_flight`
готовит сопоставимый pack-обход с PresentMon, RAM, WDDM и логами VFS.
Форматы и конвертеры можно проверять параллельно на малых данных.

Предварительный debug round trip `839df8a` на 8 комнатах прошёл
live, reopen и cooked loose. Первый запрос прочитал 60 892 B, один
отменённый результат был выброшен, в памяти оставалась одна сцена.
В тёмном annex правка изменила 273 пикселя на один код RGB.
Точный crop oracle подтвердил попиксельное совпадение undo/redo и
повторного открытия. Cook сохранил 24 проверенные вершины стыка.
`6c7b917b56bbe7777faa422ef175ecc1aa61b0b2` включает очередь и
транзакцию Save с фиксацией журнала после `persist`, отдельный журнал
`authoring_save.csv`, независимую проверку унаследованных чтений и
генератор exterior. На `c219ad6` прошли 75 тестов viewer и 54 World,
включая отказ замены файла и повторную проверку изменённой сцены.

Оба exterior pack содержат 9 657 ключей. Каждая пара pack/loose
побайтово равна через VFS. Первый pack 5 000 / 200 000 размещений
занял 27,237 / 32,476 с. Повторно записано 0 B в обоих случаях.
Исходные корпуса и метрики cook описаны в
[плане и протоколе exterior](EXTERIOR_STRESS_PLAN.md). `release_flight`
проверил один и тот же маршрут на замороженном `5ed3795` для A/B
количества размещений. При 960×600 p95 интервала Update
8,671 / 33,968 мс, p95 интервала показа 8,347 / 41,668 мс,
пик рабочего набора 458,55 / 1307,29 MiB. У тяжёлого прогона
GPU Busy p95 1,498 мс и Terrain Update p95 0,102 мс.
[Отчёт нагрузочного прогона](EXTERIOR_STRESS_EVIDENCE.md).
После окна GPU собран `6c7b917`. На этом SHA прошёл 151 workspace
тест, форматирование, строгий Clippy и строгий Tracy Clippy.
Обычный release `DA153765D9FD7C7AC50522CC66F6E610D537C2FE5FBCFA9E08D36E3BE7A96000`
прошёл A/B запуска. Медиана на 128 комнатах 2,401 → 1,509 с,
пик рабочего набора до готовности 479 → 410 MiB. Во всех четырёх
lazy запусках до первого GPU-ready прочитана одна сцена 60 892 B.
Совпали 88 пар PNG. Все восемь прогонов подтвердили два прохода
портала. [Доказательства запуска](AUTHORING_RESIDENCY_EVIDENCE.md).

`authoring_residency_proof` завершил четыре GPU запуска точного
release для 8 и 128 комнат. Оба V6 loose cook и независимый
валидатор прошли. Сохранены 24 и 100 точных вершин стыка.
Сценарий 128 комнат отредактировал 24, провёл undo/redo выгруженной
комнаты и прочитал единственный untouched annex при Save. В viewer
видимая дельта стыка 506 пикселей с точным undo/redo и reopen.
Повтор большой terrain suite на `6c7b917` завершил шесть GPU
сценариев и четыре штатных cook. Старый Python verifier ожидал
авторские высоты до первого допуска scene, где их ещё нет.
Поправка `d304b4a` прошла полные трассы `5ed3795` и `6c7b917`,
12 Python тестов и 13 отрицательных контролей. Сохранено точное
совпадение live / reopen / repack / loose. Измеряемый Rust тот же.
`terrain_overview_runtime` снял две Tracy-трассы точного `6c7b917`.
На 200 000 размещений p95 внешних стриминговых Update зон
26,16 мс, в том числе texture 12,43 и geometry 13,60 мс.
На корпусе с 5 000 размещений p95 суммы 0,637 мс. Логи в
`artifacts/exterior-stress/tracy-6c7b917`. `release_flight` повторил
5k маршрут с 512 KiB. Резерв достиг ровно 524 288 B. Подтверждены
398 ограниченных mip запросов, 204 вытеснения с GPU release и
непрерывное покрытие terrain. [Отчёт](EXTERIOR_STRESS_EVIDENCE.md).

От `609e98f` начато устранение полных texture/geometry обходов.
[План и контракт размещений](PLACEMENT_RUNTIME_PLAN.md) сверены с
`TextureView`, coarse/prefetch, edit/undo и GPU readiness. Оригинальные
страницы Sunset Overdrive, Horizon Zero Dawn и Ghost of Tsushima
перечитаны для границ времени жизни и стоимости активации. Rust
1.99.1 принял `GlobalAlloc`. `Vec::new_in` вернул E0658. У Bevy
0.20.1 доступен отдельный профиль heap `trace_tracy_memory`.
`terrain_tiles` · Astra / high ведёт точный spatial query в
`.worktrees/texture-runtime`. `terrain_overview_runtime` · Astra / high
ведёт единый спрос и привязки в `.worktrees/geometry-runtime`.
`release_flight` · Sol / high готовит повтор сцены и allocator trace.
Общая сборка и GPU измерения проходят через корневого координатора.
`b2b5d37` готов в изолированном дереве. Три теста подтвердили прямую
эквивалентность точной проекции для главного вида, портала, prefetch
и экстремальных координат. В контрольном наборе из 50 000 объектов
проверено максимум 16 точных кандидатов. Интеграция в
`.worktrees/geometry-runtime` строит индекс в worker, сохраняет
coarse floors и публикует заменённые позы вместе с индексом.
Для измерений baseline `6c7b917` побайтово совпадает по исходникам
Rust с `609e98f`. Обычные трассы и heap-профиль запускаются отдельно.
Кандидат `80a9d4f73505438f590c39a936a670a3c2c809d0` прошёл 80
viewer тестов и два строгих Clippy. Независимая проверка подтвердила
coarse, prefetch, приоритет main и время жизни handles. Добавлена
проверка одинаковых material bindings и двух разных материалов на
одном texture slot. Точный общий release собирается в `.worktrees/geometry-runtime`
(сеанс 24159). Сборки и хеши `artifacts/placement-runtime/build-80a9d4f`,
скрипты A/B и отдельного heap capture в `artifacts/placement-runtime`.
Сборка 24159 завершилась с кодом 0. Прошли 156 workspace тестов,
fmt и строгий Clippy. Frozen ordinary SHA начинается `CB47ECA2`,
Tracy `90F2D91F`, cooker `F41601D1`. Точный обычный A/B на обеих
нагрузках запущен `release_flight` (сеанс 29127). Далее зарезервированы
Portal Lab packed/loose и editor round trip у `authoring_residency_proof`,
потом инструментированный 200k маршрут у `terrain_overview_runtime`.
Общий source commit остаётся `80a9d4f` во всех кандидатах.
Обычный A/B 29127 завершён с кодом 0. На 200 000 размещений
p95 показа 41,669 → 8,353 мс, p99 149,999 → 16,657 мс.
p95 Update без attach 32,566 → 11,037 мс. Редкие массовые
привязки ещё дают p95 82,536 мс. Все четыре pack-прогона
подтвердили покрытие, текстуры, диапазоны и полное множество
mesh ID с исходными позами. [Доказательства](PLACEMENT_RUNTIME_EVIDENCE.md).
Завершены четыре Portal Lab маршрута packed/loose до и после
правки. Они подтвердили обе стороны портала и равенство всех 22
PNG по backend для каждого слоя. `sculpture-west` сохранил ID,
base и marker после live egui undo/redo, Save, reopen, cook и repack.
В Tracy 200k p95 внешних зон 26,164 → 1,948 мс. Выбросы attach
разложены на лог поз p50 71,313 мс и команды привязки p50 0,889 мс.
Bevy PostUpdate остался около 9 мс. Два обычных старта 200k в
каждой сборке дали медиану 3,643 → 3,253 с. Все процессы закрылись.
Heap-профиль подготовлен как независимый режим. Исходные аллокации
в этом этапе ещё не захватывались. [Контракт памяти](PLACEMENT_RUNTIME_PLAN.md).

Принятый Rust изменения размещений находится в `7cdf2fe` и
побайтово совпадает с измеренным `80a9d4f`. По уточнению пользователя
следующий замер сравнивает прежний наклон и горизонт при том же
движении. [Контракт ракурса и облегчённого trace](FLIGHT_VIEW_PLAN.md).
Закрытый приёмочный срез портала продолжает подтверждать две стороны
и имеющуюся авторскую правку проёма. Полные endpoint edits остаются
отдельной задачей после замера ракурса.
`authoring_residency_corpus` · Sol / high ведёт `--flight-pitch` и
`flight_setup.json` в `.worktrees/terrain-flight`. Первый слот Cargo
закреплён за ним. `terrain_overview_runtime` · Astra / high меняет
geometry trace в `.worktrees/streaming-tracy`. `release_flight` ·
Sol / high ведёт только измерения и независимую трассу в
`artifacts/flight-view`. Интеграция `work/flight-view-integration`
в `.worktrees/frame-pacing-analysis` на `41caf54`. Схема сводной
записи `attach_group` плюс `instances`. Пары 960×600 вниз/горизонт,
3440×1440 горизонт/вниз с теми же данными и бюджетами.
`cbd05e3` прошёл семь focused проверок ракурса и metadata опций.
Новый trace в `e1eaae5` использует размер группы без обхода
участников. Интеграция `12134b35faf899b2e78a456ff7c487cd99042825`
прошла обычные и Tracy Clippy, fmt и workspace tests, build 43857
завершился с кодом 0. Frozen viewer SHA `A290E7054C301A1214B1B4E056B742730F27C7B958958F9C3A12A8848B6D7958`.
`authoring_residency_proof` запускает Portal Lab с подробными ID до
пары горизонта. `terrain_tiles` обновляет поставляемый validator в
`.worktrees/terrain-tiles`. Скрипты парного прогона в `artifacts/flight-view`.
На `12134b3` packed Portal Lab вернулся в courtyard после двух
переходов. Совпали 22 PNG с предыдущим release. Строгие проверки
mesh, texture, terrain и окружения прошли. Все 40 attach строк
содержат `instances=1` и точные исходные ID/позы. Режим полёта
запущен на том же viewer в сеансе 54842. Физические кандидаты идут
строго последовательно, runtime получает один и тот же pack.
Сеанс 54842 завершил четыре прогона и все внешние проверки.
Горизонт дал 57,77 / 60,04 FPS и p95 показа около 41,66 мс.
Вид вниз дал 116,83 / 114,09 FPS и p95 около 8,35 мс.
Старты горизонта до первого main-view GPU ack 3,838 / 3,899 с.
Скачок при X≈1920,35 на запад воспроизведён в обоих разрешениях,
336,328 / 342,838 мс по шкале Update. Групповых привязок на этом
кадре нет. [Результаты ракурсов](FLIGHT_VIEW_EVIDENCE.md).
Диагностический Tracy того же source SHA собран в сеансе 20309,
SHA `BC28B345A0C19F5E6052E07DC994509A3F3009772BCE42148CABEA27C5C7D7BC`.
`terrain_overview_runtime` ведёт отдельную пару 960×600 с окном
захвата около 45 с для движущейся камеры и начала западного участка.
Поставляемый `--pitch` валидатор `d78350c` прошёл три архива и
отклонил неверно объявленный нулевой угол.
`27e32f4` сохранил вызов из overview verifier. Архивная пара
308,022 с / 1 круг и семь Python контрольных тестов прошли.
Tracy пара 960×600 завершилась с кодом 0. На сопоставимом
восточном X=240–600 p95 общего placement demand 1,291 → 28,791 мс,
Bevy PostUpdate 8,452 → 11,294 мс. Разворот воспроизвёл 342,172 мс
при X=1920,3865. В этом интервале измерена CPU работа Bevy по
специализации материалов, подготовке мешей и очереди. Порог
кадра на горизонте остаётся открытым. Следующие изменения стоит
проверять на обоих ракурсах. [Отчёт](FLIGHT_VIEW_EVIDENCE.md).

## Точный экранный спрос на горизонте

База `12134b35faf899b2e78a456ff7c487cd99042825`. В секции
X=240–600 горизонтальный p95 общего placement demand составляет
28,791 мс. Сохраняем максимум пикселей по каждому texture/mesh slot
в каждом виде. Максимум также задаёт приоритет, поэтому обязателен
точный результат, включая отсутствие запроса и mesh floor 0.

Решение для проверки. Разделить тот же пространственный индекс
на группы по паре texture/mesh slots, сохранив исходный ordinal
для picking и привязок. Вычислять объём отсечения один раз на вид.
В группе обходить ближнюю часть дерева первой. Отсекать ветку по
пределу экранного размера лишь при доказанной верхней границе ниже
уже найденного целого максимума. Ветка около near plane и сомнительное
округление возвращают консервативный предел или точный обход. Общий
порог из двух слотов равен меньшему из их максимумов, отключённые
слоты в данном виде пропускаются. Не добавлять лимит видимости,
новую запись в pack или per-frame выделение на обход. Линейный
объём индекса измеряется вместе со стартом.

Прочитаны оригиналы Ghost of Tsushima стр. 69, 73–74, 94 и Sunset
Overdrive стр. 125, 127. Пространственное отсечение и независимый
учёт подготовки CPU применимы к нашему профилю. Другие представления
экземпляров, прошлокадровый depth и размеры зон этих игр не переносим.

Проверка перед реализацией. Полный скан даёт независимый максимум
для повторяемых слотов, отдельно main / видимый portal / prefetch.
В набор входят near/crop/plane, разные меши с одной текстурой и
обратное, экстремальные координаты и вырожденные границы. Существующие
проверки stable ordinal и подмены позы сохраняются. Разреженные дальние
и массовые видимые объекты должны подтвердить фактическое сокращение
точных проекций. Измерить 960×600 горизонт/вниз и 3440×1440 горизонт
на неизменных pack, маршруте и бюджетах прежним PresentMon.
Сравнить p95/p99, startup, память, readback/покрытие, совпадение
Portal Lab. Сопоставленный Tracy 960×600 проверяет именно placement
Update. Отдельно фиксируется поворот у X≈1920 даже с быстрым demand.
162 workspace теста были базой. После слияния workspace test, fmt,
строгий Clippy с Tracy и обычным build, release SHA и clean diff.

Самопроверка плана. Разбиение по паре слотов допускает общее дерево
для группового максимума без дублирования размещений. Отсечение
сохраняет оба раздельных видовых результата и их приоритеты.
HashMap остаётся за пределами точной проекции. 200k corpus и прежний
Portal Lab проверяют разные контракты. Число специальных случаев
округления и стоимость bounds должны быть оправданы измерением.
`terrain_overview_runtime` · Astra / high независимо расшифровывает
Bevy turnaround без Cargo/GPU. Реализация планируется в
`.worktrees/texture-runtime`, скрипты замера в игнорируемых artifacts.

`terrain_tiles` · Astra / high начал реализацию из `50e6976`.
`release_flight` · Sol / high готовит обычные пары PresentMon в
`artifacts/horizon-demand`. `authoring_residency_proof` · Sol / high
готовит packed Portal Lab и повтор обычного editor/cook. Оба ждут
отдельного GPU слота. `terrain_overview_runtime` · Astra / high
сверил Bevy 0.20.1. Новый набор видимых entity включает работу
iter_to_queue для вставки в view bins. Обновления материала или
Mesh3d могут сбросить per-entity cache даже вне текущего вида.
Кадр 1545 перебиндил 49 976 экземпляров; после первой земли
ledger содержит 546 смен текстуры или fallback по 88 слотам.
Поворот yaw не меняет view specialization key. Фактические
cache hits/misses пока не измерены. Подготовка matched Tracy и
проверка доступных публичных счётчиков продолжаются.

## Редактирование сторон портала

Независимый срез §7.1. `WorldEditor` и egui сейчас меняют размер
открытия, а `PortalEndpoint` редактируется только в исходной записи.
Сохранить связь под тем же ID. Добавить атомарный editor command
для A/B (space ID, поза каждой стороны, half size). Структурная рама
остаётся исходной геометрией. При применении валидировать все поля
вместе через действующий world validator. Undo и redo восстанавливают
тот же полный снимок. Обычный editor, reopen и cook используют один
reader слоя и одну функцию применения изменений к world index.

Редактируемый sparse layer переходит на собственную версию 7.
World index и scenes остаются V6 по неизменной схеме. Для reader
версии проверяются по типу записи. V6 user layer явно отклоняется,
producers, fixtures и документация переходят на текущий слой.
Слой записывает ID и только изменившиеся поля A, B и half size.
В journal и runtime хранится полный проверенный снимок связи.
Правка ширины не переопределяет стороны. Структурная рама остаётся
в исходном world index.
Ключи VFS не меняются. Cook перепубликует world index, а продукт
сцены/terrain/asset переиспользуется при неизменных входах.

В egui сохранить быстрый resize. Поля сторон в раскрываемом блоке.
Выбор состояния привязан к portal ID и сбрасывается при undo/redo.
Выбранная связь остаётся доступной при правке, даже если больше
не инцидентна текущему пространству. Две стороны применяются одной
командой, поэтому их можно поменять местами. Сменить `SceneIndex`
до следующего выбора пути и render view. Материалы и room-scene
ревизия не получают изменений от одной только связи.

Проверки. Unit/contract проверяет конфликт пространства, неверный
поворот, выход структурного угла за границу, целостную отмену и
повтор, round trip слоя при лениво открытых данных и explicit V6
rejection. Egui тест использует обычные элементы выбора/применения,
а не вызывает внутренний setter. GPU Portal Lab следует обычному
маршруту с версиями base и edited. Меняет позу плоскости в пределах
совпадающего проёма, проверяет mapped pose двух переходов, подгрузку
с нерезидентной цели, удержание, снятие спроса и паритет одного
edited результатов в loose/repack. Использовать отдельную копию.
Смена самого помещения проверяется в editor/index oracle с валидным
третьим пространством. Старые GPU артефакты и V6 layers сохраняются
как исторические входы соответствующих frozen binaries.

Самопроверка. У связи один стабильный ID, валидация атомарна и
не требует загрузки сцен. Версия принадлежит изменившемуся слою,
поэтому прежний cooked world служит независимым контрольным входом.
Камера берёт новый candidate из обновлённого SceneIndex, а room
lifecycle остаётся привязан к space ID. PDF Marcelis с. 14, 18,
75, 82 подтверждает сохранение связей по записям и общий доступ
к слою через VFS. Sunset с. 57, 65, 75 отделяет авторские связи
зон от политики допуска и mip. Опыт проектов не задаёт бюджеты Mundus.

В точном 200k pack 288 пар слотов, включая 96 одиночных landmarks.
Obelisk составляет 149 928 размещений, sculpture — 49 976.
Первый верхний предел через прямоугольник узла оставил 100 000
точных проекций в контрольном видимом наборе. Граница через максимум
диаметра одного потомка дала 6 990 на тех же данных
и сохранила независимый точный максимум. 83 теста viewer bin прошли.
Обычная матрица и парная Tracy подготовлены, исторические baseline
прошли повтор внешних проверок. Пакетный Portal Lab и live editor/cook
подготовлены без запуска. Сборка фиксируется после review по SHA.

World/schema endpoints у `authoring_residency_world` · Astra / high
в `.worktrees/terrain-edit-world`. UI у `authoring_residency_corpus`
· Sol / high в `.worktrees/terrain-flight`. Оба на базе `50e6976`,
без тяжёлых команд до завершения текущего замера. Авторский слой V7
записывает только затронутые стороны и aperture.

Пользователь разрешил форк зависимости для исправления её кода.
Для Bevy 0.20.1 причина дорогой подготовки на западном развороте
проверяется по видимому набору, грязным записям и per-view cache.
Публичные ресурсы уже дают видимый набор и дельты, размеры кэша,
признак его сброса и счётчики повторов. Точные cache hits и число
internal work items требуют либо парных наблюдений до/после, либо
локальной диагностической правки зависимости. Возможный форк
проверяем на той же видимости, настройках и маршруте.

## Измерения точного запроса и ветка сторон портала

Чистый кодовый commit `f76a462519885be913d4d07f1dc29182018ba876`
собран в обычной и Tracy конфигурациях. 163 workspace теста,
fmt и оба строгих Clippy прошли. [Отчёт](HORIZON_DEMAND_EVIDENCE.md).
Обычный прогон 960×600 горизонт 57,77 → 95,08 FPS, 3440×1440
60,04 → 93,52 FPS. На 3440×1440 p95 показа 41,66 → 24,99 мс,
готовность GPU от запуска 3,899 → 3,438 с, пик рабочего набора
1428,30 → 1435,75 MiB. Отдельный паузный кадр на развороте сохраняется
и достигает 356,72 мс. Вид вниз ближе к прежнему по кадрам, CPU p95
выше на 1,03 мс. Все три обычных следа проверены strict oracle.
Tracy процесс по тому же commit прошёл весь маршрут и закрылся,
идёт разбор сохранённой трассы. Packed и editor round trip f76
запускаются последовательно до выделения Cargo для сторон портала.

Схема `bc3dab655f8eeab16818d74abca397f20a731fd2` и UI
`2811ba8d0597b1b73afb0a1f26c0eaf4abdb7178` интегрированы
в `.worktrees/terrain-flight` поверх того же f76. Тест экспорта
`6213d00b37782c1cc3db477e0f953149d8a51b5b` задаёт +0,125 м по X
на стороне observatory из обычного egui, сохраняет слой V7,
проверяет идентичные rotation bits и отсутствие override для A.
Отдельная правка на третий space проверяется через обычные выбор
и undo/redo. Оба Cargo-теста ожидают освобождения физического слота.

Tracy на `f76a462` подтвердил 28,791 → 2,756 мс p95 placement
и 28,888 → 2,867 мс суммарно на восточном X=240–600. Западный
373,1 мс совпал по позиции. Render Bevy перекрыл 364,9 мс,
включая specialization 180,3 мс и queue 79,9 мс. Bind и attach в
следующем кадре. Обычный packed Portal Lab совпал по 22 PNG,
40 singleton attaches и четырём ID. Реальный terrain brush,
undo/redo, save и cook совпали по кадрам, семи общим рёбрам и
13 изменённым точкам шва. `f76a462` fast-forward в основную ветку.

## Диагностика Bevy на развороте

Сначала использовать доступные данные Bevy 0.20.1. Включаемая
существующим Tracy-конфигом диагностика наблюдает только основной
вид. Считать `visible`, `added`, `removed`, `dirty`, view wipe,
размеры карты specialization до/после и pending retries из
существующих коллекций. Привязать выборку к render frame. Спаны
сами отделяют specialization, queue и GPU mesh collection.
Проба не обходит placements, не меняет visibility, не мутирует
кэши и не устанавливает систему в штатной сборке.

Проверка. Сборка обычная и Tracy, существующие строгие тесты и
тот же 960×600 горизонт. Доказать одно непрерывное множество
выборок главного вида, нулевые/ненулевые переходы, сопоставимость
с кадром X~1920 и исходным фреймрейтом. Полный маршрут и GPU
readback/ресурсы остаются независимым контролем. Итог описывает
дельты и размеры, без вывода точных cache hits из этих агрегатов.
Дополнительная локальная правка Bevy разрешена пользователем,
если для решения нужны internal work items и история прежнего
pipeline ID. Не отключать общие уведомления material changes:
пересборка bind group и instance binding index по-прежнему нужна.

Самопроверка. Отделяем сбор диагностики от изменения пайплайна.
Публичная проба ограничена по стоимости временем на два вида и
размерам данных, поэтому пригодна для захвата уже измеренного
маршрута. При достаточных данных можно обосновать минимальный
локальный форк. При доминировании первой видимости и batch queue
рассматривать пространственное instancing с текущими ID.

## Подтверждённая правка сторон

Ветка `work/portal-endpoints-integration` заморожена на
`2f785bdf4c69a36c19a96f932c0eaee9fcac6737`. Два egui smoke
обнаружили скрытый Save при раскрытии сторон на 960×600. Прокрутка
окна сделала его доступным, и тест нажимает кнопку после wheel.
Независимый world test сравнивает декодированные `f32` поля и
структуру sparse слоя. 168 тестов, fmt и оба Clippy прошли.

Физическая проверка `run-2f785bdf` завершила 16 стадий. Из обычного
widget Save получен слой V7 с B.x −6 → −5,875 и неизменной A.
Вход камеры X −5,680 → −5,555. Обе стороны, закрытое/позднее
удержание, снятие спроса и отказ старой позы прошли. Repack
переиспользовал 13 ключей. Снимки 22 PNG и активный index
совпали между pack и loose. Код интегрирован с точным source diff.
[Отчёт](PORTAL_ENDPOINTS_EVIDENCE.md).

Диагностика main-view render у `terrain_overview_runtime` в отдельной
`.worktrees/streaming-tracy`. `7fa6842` с реализацией перенесён
поверх V7 в `715cb95d3e5cc6dc8cdf7b03787baae93acf92a4`.
Проверки и Tracy release начались после освобождения физического
слота Portal Lab, сеанс 29195. Счётчики печатаются только при
активном соединении Tracy. Исходный `f76a462` захват неизменен.

Окончательная диагностика `715cb95` прошла весь GPU-маршрут.
3682 последовательных Tracy проб на одной камере. На Render 3011
видимость 0 → 167 095, кэш 12 520 → 167 108, dirty, wipe и retries
равны 0. Recorder 343,876 мс, Render перекрыл 335,646 мс.
Specialization 178,685 мс, queue 70,496 мс. Ранний кэш на 200 011
записей сократился до 12 520. Все 922 кадра уменьшения имели dirty
записи и ни одного wipe в интервале. Требуется локальное сравнение
прежнего и текущего pipeline key/ID для тех же объектов, чтобы
отделить обязательную invalidation от возможной экономии. Остались
отдельные расходы из-за видимости и очереди. 168 workspace тестов
с Tracy, оба Clippy, fmt и release прошли. [Трасса](RENDER_TURN_EVIDENCE.md).
Диагностика интегрирована. Полный Tamriel, cold-start и целевые
120 FPS / 0,5 мс streaming остаются открытыми. Все процессы закрыты.

## Идентичность ключей Bevy и неподвижная камера

Прошлый turn классифицирован как progress. Основа чистая
`b65111e`, точный диагностический код `715cb95`. У Bevy 0.20.1
`base_specialize` всегда вызывает `World::resource_scope`. Внутри
`SpecializedMeshPipelines::specialize` найденная пара key/layout
возвращает уже существующий ID. В том же Bevy `prepass_specialize`
использует готовый read-only `get_pipeline` перед resource_scope.
У обычного PBR этот путь можно проверить независимо от правил
инвалидации entity cache, привязки материала и смены LOD.

Сначала локальный эксперимент с копией закреплённого `bevy_pbr`.
Контрольный режим вызывает исходный путь. Выборка 1/64 по полному
MainEntity ID хранит предыдущий `(ErasedMaterialPipelineKey,
MeshVertexBufferLayoutRef, CachedRenderPipelineId)` в пределах
того же view. История переживает dirty-update, очищается при
реальном удалении entity, wipe или исчезновении view. Сравнивать
полные типизированные значения. Дедуплицировать на кадр и
раздельно считать прежний и новый key/layout/ID. Не замещать
специализацию и не менять pipeline в диагностике. Точный source
и standalone patch остаются в локальном измерительном checkout.

В отдельном режиме того же release ранний `get_pipeline` для
общего PBR кэша возвращает тот же ID на точное совпадение.
На miss работает исходный `resource_scope`. Существующая логика
view dirty, bind groups, mesh assets, queue и shadows неизменна.
Снять 960×600 горизонт без изменения качества в control/candidate
с одинаковым бинарём и отдельной диагностикой истории ключей.
Проверить head/lock и хеш исходного `bevy_pbr` из registry,
точное совпадение ID раннего get и штатного specialize в
диагностике, строгие near/far/mip/LOD/readback, turn wall time,
CPU Render/spec/queue, p95/p99 показа, startup, память. Сравнить
exact portal scene на обоих режимах при кандидате на принятие.

Независимый срез. Пропускать повторный placement collect при
точно совпадающих main space, TextureView/crop, portal view и
active, а также неизменной опубликованной ревизии placement
inputs. Менять ревизию при публикации, снятии и принятом pose
refresh. Сравнение выполняется до обхода и клонирования. Потребители
всё ещё обслуживают очереди и eviction. Проверка сравнивает с
исходным полным сканом при движении, resize, сменах portal view,
admit/remove и edit. Измерить устойчивое состояние с неподвижной
камерой на 200k и прогнать реальный маршрут и editor/cook.

Самопроверка. Найденный точный общий pipeline совпадает с тем,
который используется существующей функцией. Два режима не
разделяют данные и настройки видимости. Память истории ограничена
выборкой и жизнью view/entity. Второй срез опирается на явно
опубликованное изменение, без квантования камеры или порогов.
Ghost с. 69, 73, 74, 94 связывает расходы видимости с размещениями,
Sunset с. 125, 127, 151 показывает отдельную стоимость допуска и
готовности, без переноса их платформенных лимитов на наш код.

Эксперимент `251284d1d02abb73873b5e3454ed966bfc0d4183` находится
в `.worktrees/streaming-tracy`, оригинальный registry сохранён.
Патч проверяется `MUNDUS_PBR_FAST_PATH=0|1`, история выключена
у обоих замеров и включается отдельным `MUNDUS_PBR_HISTORY_CSV`.
Tracy-исполняемый файл SHA `33832A09C9C8007CA3F83A01A450BF519F6BB9E4CFDBA2CCCDF06B096CC88865`,
обычный release собирается. `release_flight` готовит сериализованный
runner, `terrain_overview_runtime` владеет сборкой.

`terrain_tiles` подготовил `4afa186472dfad9ae1328f6f416b0cf6229ef781`
в `.worktrees/texture-runtime`. Показуемая ревизия меняется только
при трёх реальных изменениях resident. Визуальный вход сравнивается
точным сравнением значений, без порога движения.
`authoring_residency_proof` проверил байты packed index и сделал
одиночный loose override поворота камеры для покоя на горизонте.
Pack base остается неизменным. Все крупные сборки и GPU-прогоны
по-прежнему идут по одному слоту.

## Подготовка локального исправления Bevy PBR

Изолированный A/B `251284d` с историей выключенной воспроизвёл
356,132 → 235,453 мс recorder у X≈1920,3. В главном Render
specialization 176,374 → 68,408 мс. В отдельном запуске
полный `(type, key, layout)` и pipeline ID совпали у всех 2405
наблюдений mesh, возвращённых в поле зрения в кадре пика.
Отдельный обычный A/B проверит величину без Tracy.

Для переносимого исходника взять пакет bevy_pbr 0.20.1,
SHA registry `1138d6ed9bbcc43a4d83878062869c20d4292f1112b177acfc1a20cf6ae14f3e`.
Пакет содержит upstream commit `a0577b5c6a7b208719dd761c5c6a7a539e472a97`.
Зафиксировать baseline исходников отдельным локальным commit с
MIT/Apache лицензиями и явным происхождением. Второй commit
добавляет ранний точный get_pipeline в base_specialize и
относительную Cargo patch-ссылку. Остальные crate из registry.
Простой checkout должен собираться штатным offline/locked Cargo
без env, внешней сети или необходимости генерировать форк.
Экспериментальные history и toggles остаются только в artifacts.

Проверки после подготовки. Обе locked release сборки, workspace
fmt/test/strict Clippy. На точном интегрированном обычном binary
горизонтальный 3440×1440, строгий основной маршрут, двусторонний
Portal Lab и editor round trip. Tracy подтверждает порядок и
затраты. Сравнение одинакового полного ключа и layout было
проверено через неизменённый штатный вызов. Shader/material
updates, queueing и его dirty-rebind, view key, shadow pipelines,
схемы и бюджеты сохраняют свои контракты. Сохранять оптимизацию
только при подтверждении обычным A/B и отсутствии регрессий.

Самопроверка. Патч исключает частный дорогой доступ к уже
найденному pipeline и не меняет политику инвалидации. Результат
проверяется на exact ID, независимых PNG и supported cache miss.
Включение отдельного закреплённого crate даёт воспроизводимую
сборку с обычными командами и ограничивает сопровождаемый diff.

Полный `TracyPair`, `History` и `OrdinaryPair` закончен, все
обязательные проверки прошли. Обычный recorder 349,969 →
227,787 мс, max показа 374,989 → 241,595 мс. Обычный p95/p99
кадра почти неизменен. Три пары PNG совпали в обеих тайминговых
сериях. Подробности исходников, чисел и границ вывода записаны
в [отчёт](BEVY_PIPELINE_LOOKUP_EVIDENCE.md).

В `.worktrees/geometry-payload` производственный baseline
`4bf1f3c` проверен по 150 upstream файлам. `b700db9` меняет
в исходнике crate семь строк. 151 файл из Git при Windows
`core.autocrlf=true` воспроизвёл исходные байты. Fork и
stationary commit `4afa186` объединены в
`d822ebde4297ea9a67288dbcf54ae662ab0ef418`. Для этого SHA начаты
focused/общие Cargo проверки и release через `terrain_tiles`.
`authoring_residency_proof` готовит один сериализованный сценарий
полного 3440×1440 маршрута, покоя и Portal Lab на точном release.

## Проверенная общая production сборка

`d822ebde4297ea9a67288dbcf54ae662ab0ef418` прошёл 168 workspace
тестов, 5 focused, fmt, строгие ordinary/Tracy Clippy и обе
offline locked сборки. При неподвижной камере p95 placement
1,643940 мс → 0,000590 мс, два startup rebuild и ни одного
за 959 устойчивых Update. Полный 3440 горизонт дал 102,33 FPS,
p95 / p99 показа 16,677 / 25,005 мс, west peak 237,470 мс,
готовность main GPU 3,006 с, рабочий пик 1434,309 MiB.
Packed Portal Lab, обычная кисть и точный V7 endpoint edit
прошли на том же SHA. Два новых edited backend дали 22 пары
одинаковых GPU PNG. Все процессы закрыты. [Отчёт](BEVY_STATIONARY_EVIDENCE.md).

Измеренное ускорение опирается на общий PBR cache. Наблюдение
и обычный production патч используют только полный ключ/layout.
Остаются per-entity mesh collection, очередь, подготовка теней
и steady CPU. Следующий масштабный выбор требует сравнить
пространственные партии с текущими Mesh3d при той же геометрии,
тенях, видимости и authoring IDs. Полная приёмка Tamriel остаётся
открытой.

## Нативные статические mesh batches

Предыдущий turn — progress. Чистая цель `eb9f3f4`, точный release
`d822ebd`. Западный пик 237,470 мс после общего lookup. Остаток
обрабатывает множество per-entity draw/transform/cull записей.
Переиспользовать PBR native direct draw, один физический entity
на группу и один storage buffer штатных `MeshUniform`. Обычные
PBR и shadow prepass уже используют общие SetMeshBindGroup и
DrawMesh. Привязать group buffer к тому же `model_only` layout
с текущим mesh metadata slab. Draw range 0..count, прежние
vertex/index slabs и материал. Shader и визуальный preset
остаются штатными. Главный вид и RTT уже direct, этот режим
передаётся теневым видам. Нет световых карт, skin/morph и
прозрачных материалов в первой группе. Поддержку storage и
лимиты binding/bytes проверить до группировки.

Ключ runtime группы — space, mesh slot, точный material key
и трёхмерная ячейка 128 м от origin bounds. Разбить заполнение на
группы до 256 экземпляров, singleton остаётся обычным mesh.
Ячейка и sub-batch ограничивают cull/upload, а логические IDs
сохраняются. Точный origin bounds [0,−96,0] даёт 5682 mesh draws
включая 382 singleton и 5300 групп для 199522 членов. Сами 200k placement
records и PlacementIndex сохраняют дельты и собственную логику
спроса. Mesh lod и mip публикуются существующими потоками. Draw
назначается нескольким логическим ordinals с точным material
slot и консервативным union bounds; `NoAutoAabb` сохраняет их при
LOD swap. Оригинальные cooked V6 records и V7 user layer неизменны.
Первый A/B включает группы явно в JSON и использует cooked opaque
mesh placements. Авторский runtime использует индивидуальные draws,
сохраняет edit/undo/cook; cooked переоткрытие допускает группу.
Runtime budget измеряет фактические bytes штатной раскладки. При
недоступном storage или исчерпанном отдельном лимите должна
сохраниться геометрия через штатный индивидуальный path.

Отдельные исполнители владеют vendor renderer и Mundus stream.
API re-export `bevy::pbr::StaticMeshInstances` из `Arc<[Affine3A]>`,
`StaticMeshInstanceBuffers` с проверкой `MainEntity` и точного
готового mesh id. Связь group source → uploaded buffer → draw
не допускает одиночный представитель при upload. Подготовленный
буфер кэшируется по poses, bindings, LOD/slab и владельцу, снимается
после удаления. Перебиндинг Mesh3d работает по физическим draws,
trace attachments сообщает логические placement ID и число членов.

Проверка. Независимый полный partition scan проверяет отсутствие
дубликатов/пропусков, объём и union каждой группы. Снять real GPU
A/B одного файла по JSON на 200k, 960×600 для первой проверки,
разворот, p95/p99, startup, peak WS, WDDM, тени и снимки маршрута.
Сравнить фиксированный PBR/shadow/RTT readback на малой авторской
сцене с настоящей группой. Отдельно проверить отсутствие draw до
buffer-ready, смену LOD и активного material binding, unload и
возврат. Сохранить наклон и настройки качества. Обычный Portal Lab
и authoring→edit→cook roundtrip остаются отдельным контролем.
Прототип измеряемой ветки принимается по фактическому rendering,
production включение по умолчанию требует подтверждения parity.

Прочитаны Ghost с. 69, 73, 74, 94, Sunset с. 56, 61, 74, 127 и
GPU-driven instancing, строки 127–181. Независимые авторские
идентификаторы и flat GPU model records применимы. Другой API,
GPU-driven compaction, гранулярность shadow и лимиты платформы
не заимствуются. Локальный пример Bevy 0.20.1
`examples/shader_advanced/custom_shader_instancing.rs` рисует
Transparent3d своими шейдерами. Native mesh bind оставляет
реальные PBR и shadow модули. Самопроверка. Модель сохраняет
каждый transform, readiness и логику residency. Ключ меша и
state материала остаются оригинальными. Пользовательский
переключатель изолирует эксперимент до A/B на том же preset.

Native bridge у `terrain_overview_runtime` · Astra / high в
`.worktrees/terrain-overview-runtime` с первым Cargo слотом.
Runtime группы у `terrain_tiles` · Astra / high в
`.worktrees/texture-runtime`. `release_flight` · Sol / high готовит
новый A/B. `authoring_residency_proof` · Sol / high копирует
малый двухсторонний fixture с положительной группой в обеих
комнатах, используя существующий generic `--route`.
Разделение per-view видимости и теней сверено с GDC Engel
с. 36, 46, 49. Геометрия и дальность освещения остаются штатными.

Candidate bridge `4c742857523826a6dee98d39765bce795a8a6144` прошёл
четыре vendor-теста и строгий Tracy viewer Clippy. Контракт
`NoAutoAabb` сохраняет union bounds при LOD swap. Driver-native
model-only layout и direct shadow slices проверены по исходнику.
App `030402dfbc7c4ab5c4ee9624df1798c13775e563` кодирует отдельный
бюджет, exact ordinal→draw, материал и физическую готовность.
Объединение `5c00ea4b66b3c0d77b896825969aedee06e20217` в
`.worktrees/terrain-overview-runtime`. `terrain_tiles` собирает
точный рабочий source. `release_flight` подготовил сравнение 960
и независимый full pack count. `authoring_residency_proof` проверил
копию Portal Lab, добавлен второй sculpture в observatory. Эталон
для группы — 13 настоящих generic readbacks, положение обеих камер,
два RTT объекта и shadow crop. Проверка отказа для одной фигуры уже
сработала на старом изображении. Код пока в изолированной ветке.

Точный кандидат `5c00ea4` прошёл 169 workspace тестов, fmt,
строгий ordinary/Tracy Clippy и обе locked offline сборки.
Положительная копия Portal Lab дала обе стороны, все 13
побайтово совпавших кадров, пять authored IDs, две формы через
forward RTT и cast shadows. Вид подтверждён точными native
буферами 352 B × 2 в двух комнатах с unload/reload. Полный
обычный 960 A/B на одном frozen файле запущен последовательно
у `release_flight`, сеанс 90862.

Обычный 960 A/B на `5c00ea4` прошёл все guards. При бюджете
64 MiB самый длинный кадр возле разворота 226,794 → 20,321 мс,
пик рабочего набора 1350,523 → 611,699 MiB, GPU-ready
2,993 → 1,321 с, 102,78 → 116,98 FPS. Все три PNG совпали
побайтно. Занято 35 115 872 B для 199 522 grouped members.
Канонический editor с параметром по умолчанию подтвердил
кисть, Undo/Redo, save/cook, две страницы, 13 seam samples и
семь общих границ. V7 widget B.x +0,125 м прошёл обе стороны
и 22 точных edited PNG в pack/loose. Физический слот освобождён.
На 3440 тот же A/B начат последовательным shell 99726 после
того, как editor закрылся. [Доказательства](STATIC_MESH_BATCHES_EVIDENCE.md)

Тот же обычный 3440 A/B закончил обе стороны. При 64 MiB
темп 111,10 FPS, кадр разворота 21,209 мс, GPU-ready 1,350 с,
peak working set 724,168 MiB. Начальный и западный PNG
совпали побайтно. На восточном отличается один RGB пиксель.
Все matched camera/terrain/mip/LOD guards прошли. Физические
процессы закрылись 15:49:16 UTC. Slot у Tracy, shell 75132.
`authoring_residency_world` независимо читает candidate diff.

Независимое review нашло несовместимость диагностического
`--route` канонического Portal Lab при ненулевом бюджете.
Проверка ожидает два ECS entity и автоинстансный bin, тогда
как west и east попадают в один native draw. `terrain_tiles`
получил узкое продолжение в отдельном worktree. Оракул должен
проверить экземпляры и готовность реального буфера, сохранив
строгую исходную проверку. Tracy процессы закрылись успешно,
остался CPU reducer. Зафиксирован exact diff кандидата.

Tracy той же группировки прошёл обе ноги. Привязка каждого
из 5994 row к пяти неперекрывающимся Update spans проверена.
5947 accepted moving Updates дают p95 / p99 5,208 / 6,418 мс.
Placement demand доминирует в 1684 кадрах >2 мс, 1641 на
западном ходе. X240–600 в обе стороны дают около 1,5 мс p95.
Надо сначала локализовать посещённые BVH nodes и точные
проекции на отрезке X1936–1905 относительно того же маршрута.
Пересмотрены Horizon p.36–42, Ghost p.69/73/74/94 и
Sunset p.128–129. Применимо отделение policy и runtime work,
работа с компактными массивами и измерение на полном потоке.
Новая форма размещения памяти обсуждается после измерения
структуры запросов. `authoring_residency_world` анализирует
контракт exact pixel oracle без изменений. Слот сборки у
`terrain_tiles`. `authoring_residency_proof` готовит
положительный канонический A/B для route patch.
## Следующая гипотеза по CPU demand

Нагрузка demand измерялась отдельно от FPS. Tracy показывает
дорогой exact максимум per texture/mesh pair. На первом
западном кадре камера X1935,37 смотрит на плотную полосу
с краем X1908,74. Сравним направления на тех же позициях
и сохраним текущую дискретизацию mip/LOD.

Минимальный эксперимент в существующем worktree воспроизводит
actual poses и размер окна из зафиксированного 3440 Tracy на
точном V6 room. Сначала по кадрам считаем посещения bounds и
листьев, near-plane escape, точные вызовы оракула и ответы по
asset pair. Сравниваем X1936–1905, X240–600 в обе стороны,
точки X1024 и несколько плотных полос. Отдельный прогон
замеряет время без счётчиков, полный скан подтверждает
выбранные предельные poses. Один предыдущий ordinal можно
использовать как стартовую гипотезу при пересчёте его
пикселей на текущей камере. Старый размер не переиспользуется.
Смена index generation сбрасывает ordinal. Если он даёт
лучший видимый размер, exact ответ публикуется даже после
отсечения всех веток. До изменения production проверяем
полные exact per-slot результаты и снижение времени.
Состояния main/portal, pose/quality и бюджеты одинаковые.

`release_flight` готовит отдельный 6-lap GPU soak на frozen
`5c00ea4`, 3440×1440 и 64 MiB, ≥300 с движения после старта.
Сравниваются память и logical residency в одинаковых окнах
X240–600 первой и последних ходок, а также загрузка/выгрузка.
Запуск только после текущей сборки и канонического GPU оракула.


Узкое исправление диагностического оракула `66853e4` готово.
Для групп проверяются native count, точный authored member,
его аффинное преобразование и наличие draw в кадре. Осталась
независимая проверка и пара обычных канонических запусков.
Рантайм admission, подготовка групп, рендер и бюджеты
измеренной сборки не меняются в этом follow-up.

Канонический `66853e4` принят независимым ревью и живой
парой. В обоих режимах прошли два настоящих перехода,
все 22 кадра совпали с архивом. Группа courtyard из двух
сохранённых authored members подтвердила GPU count,
main-view visibility и cull, освободилась и вернулась
с новым draw ID. Пик 352 B. Тени прошли в обе стороны,
портальный вид подтверждён actual GPU readbacks. Два
зеркальных отрицательных вызова verifier прошли.
91 viewer тест, fmt и строгий Clippy. Слот освобождён
16:05:23 UTC и передан `release_flight` на шесть кругов.
`authoring_residency_world` готовит отдельный офлайн
replay в `.worktrees/geometry-runtime` без Cargo до слота.

`goal/engine-foundation` fast-forward до review и GPU
проверенного `66853e4`. Шесть кругов той же measured
сборки `5c00ea4` прошли за 328,690 с чистого движения.
58 columns на каждом из 12 отрезков, 13 GPU frames,
310 near reloads, 606 far re-shows и неизменные logical
peaks. WDDM dedicated/shared 592,816/235,082 → 591,688/235,082
MiB по медианам кругов 1→6. WS 695,855 → 704,795 и private
1215,000 → 1224,805 MiB. Peak WS 738,145 MiB по счётчику ОС.
Небольшой рост RAM сохраняется. Collector пропустил первую
восточную aperture X240–600. Это отмечено как непокрытое
окно и сохранён исходный failure log. Восток 2→6 и запад
1→6 имеют исходный уровень coverage, все шесть полных
кругов сравнимы по медианам.

Тест replay `82be3ba` готов в `work/placement-demand-replay`.
216 поз, 36 независимых полных сканов, пары направлений
при тех же XYZ, отдельная проверка всех subtree bounds.
Эта работа живёт в тестовом worktree. Слот без GPU передан
`authoring_residency_world` для locked release replay.

CPU replay `82be3ba` на реальном pack прошёл все 216
эквивалентностей, 36 independent flat scans и upper
bounds. Первое дорогое западное положение повторено
в обе стороны на одних XYZ. 72 583 точных проекции
на запад, из них 71 220 целиком перед near, против
2892 на восток. Обе ориентации дали одинаковые 903
near-window bounds. Тот же набор ordinals потребовал
4,347 мс только на проекцию на запад и 0,139 мс
на восток. Повторная оценка прошлого победителя
дала −0,10% вызовов и отношение времени 0,999. Этот
вариант отклонён. Следующий замер — точная быстрая
проекция целиком перед near или более строгая
консервативная граница. Профиль не измерял объём
аллокаций в этой системе. Протокол и файлы сохранены
в [отчёте](STATIC_MESH_BATCHES_EVIDENCE.md).
## Ускорение точной экранной проекции

Предыдущий проход классифицирован как прогресс. Ветка
`f39faed` чиста, принята нативная группировка `66853e4`,
записаны шесть кругов и измерен остаток профиля. Наиболее
дорогой разворот требует 72 583 точных проекции, 71 220
из них целиком перед near. В Ghost p.94 отдельно показаны
неподвижные данные и выбор SIMD после измерения накладных
расходов. Horizon p.36–42 рассматривает этот выбор как
политику demand поверх общего I/O. Применяем к тому же exact
projector, а влияние проверяем отдельно по путям кадра.

1. Проекция всех восьми углов перед near получает общий
   быстрый проход без проверки рёбер. Порядок прежнего f32
   преобразования, деления, min/max, aperture и ceil входит
   в контракт. Строго смешанная near-plane геометрия и
   необычные координаты проходят существующее clip поведение.
   Изменение принимается только после exact независимого oracle.
2. Независимый эксперимент проверяет более узкую верхнюю
   границу в BVH на тех же rounded corners. Для каждого узла
   оцениваем максимальные разности углов по мировым осям
   в f64. Их абсолютная проекция ограничивает числитель
   и глубину одной фигуры. Сохраняем прежнюю верхнюю границу
   и округление с допуском, затем берём проверенный минимум.
   Дополнительная память индекса и цена оценки узла входят
   в замер. Эксперименты используют отдельные worktrees.
3. Оракул сравнивает исходную и новую проекцию для 216 поз
   и 36 полных сканов по 200 000 размещений, выборку границ
   обоих типов и фиксированные portal/near/extreme cases.
   Эквивалентность проверяется до таймеров. Замеры в release
   на тех же ordinals, бюджетах, пресете и фактических позах.
   Решение о слиянии учитывает p95/p99, плохие полосы обеих
   сторон, накладные расходы и корректность.
4. Ветка-кандидат проходит review, ordinary/Tracy и обычную
   физическую пару 3440 горизонта, две стороны Portal Lab,
   editor/loose/cook regression. Сравниваем p95/p99 streaming,
   прежде измеренные кадры, startup/память, GPU LOD/mip
   lifecycle и траекторию. Статусы исходной приёмки сохраняются
   до наблюдения на точном коде.

Самопроверка. Порог prune не меняет результат при равенстве
верхней оценки и уже достигнутого максимума. Округление,
пересечения near и входной плоскости портала проверяются
отдельным oracle. Портальная маска и префетч обрабатываются в
обычном проекторе. В профиле отдельно считаются work внутри
и вне GPU schedule согласно текущему протоколу.


Исполнители `authoring_residency_world` · Sol / high
для ядра проекции и `terrain_tiles` · Astra / high для
границ BVH используют `.worktrees/geometry-runtime` и
`.worktrees/texture-runtime` соответственно. Первый
владеет слотом Cargo. `release_flight` · Sol / high
готовит пару обычных запусков на тех же 64 MiB при
3440×1440. GPU слот ожидает прохождения точного oracle.
Scalar `2977e07` прошёл 216 exact per-slot сравнений,
36 полных сканов по 200 000 размещений и 6 362 024
посещённых ordinals с побитовым сравнением прямоугольников
и точными optional pixels. Отдельно пройдены near ±1 ULP,
portal crop/entrance, prefetch и нечисловые координаты.
87 optimized viewer тестов. Парный CPU replay с обоими
ядрами в одной сборке дал запад p95 5,299 → 4,482 мс,
восток 1,184 → 1,009 мс. На развороте медиана 5,134 →
4,323 мс. Это replay, цена на frame-critical thread ещё
не измерена. Сырьё и frozen oracle `d0b2734` в
`artifacts/placement-demand-replay/scalar-d0b2734`.
Слот CPU у `terrain_tiles` для `ec3fd91`. Независимый
`front_projection_review` · Sol / high проверяет scalar.

Независимое ревью `2977e07` проверило неизменность
порядка f32, первые условия near и fallback для NaN,
апертуру портала и prefetch. По raw CSV воспроизведены
все агрегаты 864 строк. Axis-only `ec3fd91`: 216
exact slot maps, 62 208 выходов пар, 36 полных сканов и
1 182 024 проверки `old bound ≥ new bound ≥ oracle`.
Западный разворот 72 583 → 7 113 точных проекций,
5,137 → 0,568 мс median. На тех же XYZ при обратном
взгляде 0,180 → 0,180 мс. По 108 записанным позам в
фактическом направлении p95 5,257 → 0,646 мс, p99
5,341 → 0,667 мс. Узел вырос 56 → 72 B, в измеренном
корпусе +1 MiB capacity. Медиана построения индекса
24,45 → 24,27 мс за шесть пар. Архив в
`artifacts/placement-demand-replay/axis-e9a986f`.

Точный combined oracle и обе release сборки у
`authoring_residency_world`. Независимое ревью extents
у `terrain_overview_runtime` · Astra / high.
`release_flight` подготовил exact grouped 3440 A/B,
`authoring_residency_proof` готовит 0/64 MiB portal
и editor/cook на общем замороженном релизе. Tracy пара
готова к отдельному аппаратному слоту после ordinary.

Combined `19dd1c1` чистый, отдельно от test-only
`8303179`. Ревью зафиксировало побайтовое совпадение
обеих функций с проверенными родителями. 216 exact
карт, 36 независимых сканов, byte-identical
`slots.csv`, `bounds.csv`, `groups.csv` и near/crop
проверки прошли. С новым ядром оба дерева дают
сопоставимый p95 4,457 → 0,572 мс, p99 4,546 → 0,602.
Открытый process 21575 собирает frozen релизы.
[Отчёт](PLACEMENT_PROJECTION_EVIDENCE.md)

Кандидат `19dd1c1`: fmt, 171 workspace tests, строгий
ordinary/Tracy Clippy и точный widget smoke прошли.
Ordinary viewer SHA-256
`9D980495A0934A8D17DFF3D24BEC1B8D44C1E5472C02247C024EF917BE240031`.
Обычные viewer/cooker и widget runner уже заморожены.
Собираются кандидат Tracy и свежая база в том же worktree.
Логи и exact source archive в
`artifacts/placement-demand-optimization/build`.

Обычный `66853e4`→`19dd1c1` 3440 с одинаковым бюджетом
GPU-групп 64 MiB завершился. Три пары PNG точные,
полное покрытие/траектория и native ready прошли.
Main GPU-ready 1,648→1,439 с, working set kernel peak
730,000→720,359 MiB. PresentMon exit 0 без CSV у обоих.
Два коротких контрольных захвата (PID file/stdout и временный display
request) не вернули sample. Причина ещё открыта.
Физические процессы закрылись, строгий route-only
отдельно подтверждён. Слот у `authoring_residency_proof`
для exact portal/editor/cook. Tracy готов мерить CPU
в паре и явно отмечать отсутствие display samples.


Portal/editor `19dd1c1` все фазы exit 0. В 0/64 MiB
подтверждены две стороны, архивация 22 PNG и 22 exact
main/portal/resident mip checkpoints. Native group
выгрузилась и вернулась без смены logical ID. Кисть
изменила 13 440 px, две страницы, 13 seam samples;
семь границ точны. Live совпал с cooked loose.
V7 endpoint B.X +0,125 м через Save/reopen/repack,
pack и loose подтвердили 22 одинаковых edited PNG,
прежняя точка приземления отвергнута. Слот закрыт
16:52:35Z и передан `terrain_overview_runtime` для свежей
Tracy пары `f39faed`→`19dd1c1`. [Отчёт](PLACEMENT_PROJECTION_EVIDENCE.md)

Tracy exact-19dd1c1-run1 завершил обе камеры и строгий
join за 3287/3286 принятых движущихся Update. P95/p99
стриминга 5,114/6,054 → 0,703/0,882 мс, max 10,601
→ 1,456 мс. На повороте, X1936–1905, p95 9,818 →
0,961 мс. Из 998 исходных кадров >2 мс все упирались
в placement demand rebuild. В новом захвате таких
кадров ноль. p95 demand нового 0,654 мс, остаётся
крупнейшей стадией. Критерий p95 0,5 мс, фактический
показ и холодный запуск остаются открытыми. Полные
точные программы и ссылки в [отчёте](PLACEMENT_PROJECTION_EVIDENCE.md).
## Стоимость обхода после уточнения границ

Предыдущий проход — прогресс. В `78a13a4` с кодом
`19dd1c1` получен Tracy p95/p99 0,703/0,882 мс на
200k пакете, 3286 moving Update без работы дольше
2 мс. Demand p95 0,654 мс. Для оставшегося бюджета
важны число посещённых узлов и цена одного вызова.
В Ghost (с.94, 102) снова сверены выбор структуры по
гранулярности bounds и накладные расходы проекции.
Horizon (с.36, 96) отделяет политику спроса от общего
движка загрузки и указывает профилирование CPU работ.
Размеры из презентаций остаются параметрами эксперимента.

1. Воспроизвести production дерево с 16 размещениями
   в листе, затем в изолированном тесте измерить 4/8/32
   и, если полезно, 64. Порядок просмотра двух дочерних
   узлов проверяется отдельно при размере 16. Строгий
   старый результат равен независимому плоскому оракулу.
   Отдельно измерить посещения/точные проекции,
   p95/p99 обоих направлений, ёмкость построенного
   индекса и startup. Производственные файлы меняются
   только для варианта, чья польза воспроизводится.
2. Проверить стоимость текущего расчёта границы.
   Первая изолированная гипотеза выносит неизменные
   абсолютные базисы камеры и параметры округления из
   оценки узла, сохраняя операции f64 и f32, включая
   aperture, clip и нечисловой fallback. Сравнить
   точные выходы раньше таймера. Отдельный worktree,
   другой слот CPU. Сложность или потеря p99 требуют
   отложить вариант.
3. Сохраняются 216 поз, 36 полных сканов, проверка
   численных пределов/near/aperture и reference main +
   portal semantics. По второму существующему пакету
   5000 размещений сверить переносимость результата.
   По принятому коду — повторная трасса штатной
   пары, вид, portal, cook/editor и проверка структуры
   GPU release. Целевые 0,5 мс p95 и 120 FPS применяются
   к актуальной интеграции с исходным пресетом.
4. Независимая проверка диагностирует пустой PresentMon
   по данным процесса, ETW и состоянию сеанса. Ранее
   пустые PID file/stdout и временный display request
   уже проверены. Проверить новую гипотезу только после
   наблюдаемого подтверждения. Статистика показа
   остаётся отделённой от CPU cadence. Точный холодный
   запуск требует подтверждения состояния обоих кэшей.

Самопроверка. Размер листа ограничивает лишь работу
одного обхода. Logical размеры корпуса, asset IDs и
формат пака живут в существующих контрактах. Производные
карты demand должны совпасть целиком. Переключение
дерева и подсчёт посещений в тестовой ветке изолируются
от пары таймеров. Выигрыш проверяется на отдельных
пространственных окнах и сравнивается с расходом RAM.

Оракул leaf `a2e9ee9` проверил 216 поз и 36 полных
сканов на каждом из пакетов 5k/200k, все поддеревья для
пяти форм и одинаковые карты всех шести вариантов.
Два прохода с обратным порядком, по шесть парных
порядков в каждом. На 200k выбранный 16→8 даёт p95
0,606→0,465 и 0,588→0,460 мс. В повторе p95 восток
0,492→0,381, запад 0,599→0,477 мс. В среднем точные
проекции 5693→3226 и ёмкость узлов 4,50 MiB в обеих
руках, живые узлы 32 834→63 946. На 5k ёмкость
72→144 KiB, p95 обоих направлений снижен, exact вызовы
852→590. Медиана построения 200k +2,2–2,7 мс. Лист
4 быстрее ещё на ≈0,06 мс p95, требует 9 MiB узлов
на 200k и 288 KiB на 5k. Вариант upper-first при 16
не воспроизвёл выигрыш. Выбрана точечная правка
`d154071` с 88 пройденными viewer тестами. Слоты,
счётчики, сырые таймеры и нативный оракул в
`artifacts/placement-demand-tuning/leaf/a2e9ee9`.

Независимое read-only измерение DisplayConfig и DWM
подтвердило две активные линии 3440×1440@120 и
2560×1440 около 120 Гц; сеанс console 1, WinSta0/Default.
В здоровом архиве Vulkan Bevy у PresentMon имел DXGI
и Composed Flip, около 120 Гц. Свежий recorder около
16,8 мс без PresentMon. Для отделения Vulkan WSI от
общего ETW подготовлен ограниченный DX12 контроль
того же viewer на Portal Lab с локальным env дочернего
процесса. Это отдельная диагностика, рабочий Vulkan
preset остаётся опорным. После CPU слота требуется
режим, показывающий actual adapter и present rows.

Предрасчёт `dcfc967` ухудшил p95/p99 обоих пакетов
в двух повторах, хотя 7 269 264 сравнений узлов
и карты спроса exact. Рост CullingVolume на 72 B.
В Rust release обнаружено изменение inlining оценки
ширины. Этот вариант отклонён. Взят только leaf 8.
Контроль DX12 запустил RTX 4070, готовую комнату и
25/25 foreground проб на DISPLAY1, но PresentMon
за 8 с снова оставил 0 строк. Vulkan-специфичной
гипотезы недостаточно. Оба процесса завершились.
Слот сборки у `authoring_residency_world` для `d154071`,
live session 93511. Независимое ревью шага leaf прошло.
[Отчёт](PLACEMENT_INDEX_TUNING_EVIDENCE.md)

`d154071` прошёл 171 workspace tests, fmt, strict
ordinary и Tracy Clippy и exact widget smoke.
Заморожены ordinary viewer
`9CA07AC51845C7DF96B8F907D18516F3F49E6B13EE8A9982A700A00E23DDFA5B`
и Tracy
`10D5E0AD3099F6A9FCBCE1677B8EC16DC89AE8D5A2100C9E30CAF91EEB572C71`.
Exact source archive, cooker и widget pins в
`artifacts/placement-demand-tuning/build`.
Обычный 3440 A/B на одинаковом 64 MiB Vulkan/V6
запущен `release_flight` в 17:14:41 UTC, shell 88887.
Portal/editor и Tracy exact arguments preflight прошёл.

Обычный `19dd1c1`→`d154071` 3440 закрыт в 17:16:37Z.
Обе стороны 3286 accepted, полный ресурсный оракул и
три одинаковых PNG. Main GPU-ready 1,447→1,435 с,
kernel WS 731,801→725,508 MiB. PresentMon no_display_samples
обоих запусков, метрики recorder отделены. Слот у
`authoring_residency_proof` на exact d154071.

`d154071` прошёл exact portal 0/64, оба перехода,
22 архивных PNG и 22 mip states в каждом. Кисть
live→cooked loose, 2 страницы/13 семплов/7 общих
границ. V7 +0,125 м, 22 edited PNG одинаковы
в pack/loose, старая точка отвергнута. 24 журнала
без ошибок. Закрыто 17:18:44Z. Слот у
`terrain_overview_runtime`, свежий Tracy wrapper
live shell 5041, output `leaf-d154071-run1`.


Tracy `leaf-d154071-run1` из 3338 Update нашёл по 3287
кандидатов с принятым движением в обеих руках. P95/p99
0,746/1,011 → 0,559/0,654 мс, max 1,735 → 1,247 мс.
Восток p95 0,498, запад 0,599 мс; на повороте p95
1,181 → 0,675 мс. Отдельно demand p95 0,507 мс.
Ноль moving >2 мс. Порог p95 0,5 мс и фактический
показ продолжают блокировать PERF. На большом
пакете лист на 4 объекта дал ещё около 0,06 мс p95 в изолированной
выборке с +4,5 MiB node capacity. Это точка для
изучения плотности узлов, ещё без физического замера.
Полный импорт Tamriel остаётся заблокированным.
## Компактное хранение узлов размещений

Предыдущий проход — прогресс. `0be03b9` содержит
проверенный лист 8 с p95/p99 0,559/0,654 мс по полному
маршруту. Запад ещё 0,599 мс. Лист 4 снижал CPU replay
ещё примерно на 0,06 мс, но поднимал ёмкость узлов с
4,5 до 9 MiB. Причина удорожания — почти вдвое больше
узлов, в каждом дублируется диапазон листа. В Ghost
(с.94, 102) повторно сверены плотность структуры,
гранулярность bounds и проверка цены копирования.
Visibility Buffer (с.4–5) показывает аналогичную цену
представления данных при большом числе выборок, но
GPU алгоритм оттуда к CPU BVH не переносится.

1. На отдельном worktree проверить узел без диапазона
   ordinal. Диапазон хранится у группы и передаётся в
   рекурсию. При совпадающем медианном разбиении он
   восстанавливается тем же start + len/2. В каждом
   узле `Option<NonZeroUsize>` хранит позицию правого
   ребёнка. `None` означает лист. Левый узел сразу
   за родителем. Размеры и индекс остаются usize.
   Сохраняются раннее отсечение, порядок ближнего
   ребёнка и вся арифметика границ. Целевой layout
   проверяется фактически, ожидание 72 → 56 B.
2. Матрица same-binary old/compact × leaf 8/4 на 5k
   и 200k. Два сбалансированных порядка, 216 exact
   карт на корпус, 36 независимых сканов, exact
   последовательности узлов при совпадающем размере
   листа и conservative upper bound для обеих форм.
   Отдельно timer, счётчики, live nodes/capacity,
   построение и весь pre-read. GUID pack, позиции
   камеры и runtime texture/geometry policies прежние.
3. Выбранный кандидат проходит независимую проверку,
   строгие обе сборки, свежий ordinary + Tracy на 3440
   и текущий exact portal/editor/cook. P95 ≤0,5 мс и
   p99 ≤1 мс сравниваются только по полному принятому
   движению. Сравнить с `d154071` как реальным baseline.
   Реальный показ и cold startup остаются независимыми.
4. Отдельно разобрать уже имеющиеся трассы startup.
   Из них можно установить источник разовых этапов
   без нового запуска и проверить, где нужны холодные
   наблюдения. PresentMon Vulkan/DX12 уже проверен.
   Без нового диагностического признака пробы не
   повторяются сверх сопутствующей записи обычной пары.

Самопроверка. Каждая группа несёт собственный начальный
ordinal range. Медиана вычисляется над числом ordinals,
левая и правая части строятся и обходятся одинаково.
Точность проверяется по каждому слоту и по всем leaf
спанам. Проверка пика памяти различает узлы, capacity
всего дерева и рабочий набор процесса. Промежуточный
ускоренный режим не закрывает весь критерий Tamriel.

Компактное хранение `f7fc06e` прошло независимое
ревью. Scratch `b382d2b` 216 поз/36 плоских сканов
на каждом из 5k/200k, exact hash, leaf span, group
и первый/последний ordinal. Оба timed процесса
закрыты. Compact4 vs текущий 8 CPU replay p95
0,451→0,387 / 0,459→0,398 мс. Узел 72→56 B.
На 200k shape4 9→7 MiB от уплотнения. Относительно
текущего shape8 ёмкость узлов и групп +2568 KiB,
build median +3,35–4,06 мс. Compact8 экономит
1016 KiB и даёт почти те же speed p95. Для native
выбран `bd1826f`, слот сборки у `authoring_residency_world`.

Probe без surface подтвердил точный RTX 4070/NVIDIA
621.14: `VK_EXT_present_timing` rev3, `present_id2`,
`present_wait2`, без GOOGLE. Подготавливается
ограниченный Win32 FIFO capabilities контроль.
В пяти стартах room стабильные 28,5–32,6 мс,
texture один выброс 113,972 мс при той же сборке,
что ранее дала 0,184. First request buffer burst
8506 B. Отдельная трассировка writes нужна для
атрибуции, cold доказательства нет.
[Отчёт](PLACEMENT_BVH_LAYOUT_EVIDENCE.md)

Сборка `bd1826f` чиста, fmt, 171 workspace tests,
strict ordinary/Tracy Clippy, widget smoke прошли.
Обычный viewer SHA `26552B9A7BE65EBA43FC7DA22CE6C730F8F470AB243C59101FA1919797FC244A`,
Tracy SHA `62DA188A5EB1991E9399865ED9F620E719BDA378C48EF399A7763C56EEB829D9`.
Оба ordinary `d154071`→`bd1826f` закрылись 17:41:03Z.
Три пары PNG точны, ресурсный оракул пройден,
GPU-ready 1,505→1,429 с, kernel WS 735,305→741,738 MiB.
Выборки Display нет. Слот у `authoring_residency_proof`.

Первая скрытая попытка HWND остановлена локальной
проверкой client size / output до vkCreateWin32SurfaceKHR.
Это не вывод о поддержке Vulkan. Корректируем
диагностику отдельно: валидный малый HWND на DISPLAY1,
фактический client rect, без рендера и без влияния
на рабочий пресет. Слот после физической пары.


Portal/editor `bd1826f` закрыт 17:43:08Z. Оба
варианта бюджета, две стороны, 22 PNG и 22 exact
mip states на режим. Brush live/cooked loose,
2 страницы, 13 seam samples и 7 точных границ.
V7 +0,125 м через Save/reopen/repack, 22 PNG в
pack/loose точны, старое приземление отвергнуто.
Слот у `terrain_overview_runtime`; fresh pair
`compact-bd1826f-run1` live 46896.
Откорректированная HWND диагностика подготовлена
обособленно, ожидает закрытия трассы и reducer.

Exact Tracy `compact-bd1826f-run1` закрыт 17:45:33Z,
reducer exit 0. 3339/3341 join, 3287/3288 moving.
P95/p99 0,542/0,632→0,507/0,608 мс, максимум
0,924→0,831. Западный directional p99 0,651→0,695.
До порога p95 не хватает 6,85 мкс. Ноль >2 мс
на движении. Все resource topology/pose gates.
PresentMon пуст. Core candidate принят за
replay exact и измеримый p95, +2568 KiB ёмкости
и +6,433 MiB kernel WS в обычной паре описаны.

Исправленный `hidden-fifo-surface-02` прошёл с
client 640×360 на DISPLAY1, driver PCI прежний.
Default и FIFO вернули timing true, stage mask 0x5.
Это queue-operations-end и first-pixel-out. Visible
0x8 отсутствует на этой поверхности. Уничтожены
instance, surface и скрытый HWND. Свойства реального
swapchain и собственно timestamps ещё не измерены.
Следующий полезный контроль presentation — реальные
отметки одного swapchain с отделением output stage от
visibility. Исходная приёмка остаётся прежней.
## Нативные отметки показа и измерение старта

Предыдущий этап — прогресс. `d35d89f` чиста, `bd1826f`
дал p95/p99 стриминга 0,507/0,608 мс, сохранил GPU
кадры и editor round trip. PresentMon всё ещё пуст.
Скрытый Win32 FIFO сообщил stage mask 0x5, а реальные
значения со swapchain отсутствуют. Это отдельная
незакрытая часть исходной приёмки.

1. Вне production собрать небольшой пробный
   Win32 Vulkan viewer с известным RTX 4070
   621.14, DISPLAY1, оконным FIFO 3440×1440.
   Свой HWND в текущем сеансе, ограниченный срок
   и число кадров. Очищаем swapchain images
   своим цветом, проверяем actual format/extent,
   поверхность и enabled device features. Запрашиваем
   только поддержанные этапы, present ID монотонен.
   Timing queue ограничена, результаты полностью
   вычитываются, QPC и домены записываются отдельно.
   `targetTime=0`, никакого режима планирования.
2. Оракул проверяет source/driver/monitor, наличие
   однозначной связи ID, полные уникальные записи,
   отсутствие нулей или явные пропуски, порядок
   timestamp и clock-domain. Queue end, pixel out
   и visible разделены. По первому моменту отправки
   пикселя или интервалу настоящего тестового окна
   нельзя выдать p95 полного Mundus viewer. Готовность
   Ext к внедрению определяется настоящими данными,
   а не наличием флага. [Vulkan timing](https://docs.vulkan.org/refpages/latest/refpages/source/VK_EXT_present_timing.html)
3. Параллельно отдельный worktree проверяет точки
   интеграции в pinned wgpu-hal 30.0.2 и Bevy 0.20.1.
   Предпочтителен малый opt-in диагностический путь.
   Изменения default и shader/settings не нужны.
   Vendor patch рассматривается после фактических
   timestamp, с явным ABI и жизненным циклом swapchain.
4. Независимо подготовить точную Tracy диагностику
   старта. Наблюдение под прежним BufWriter измеряет
   только реальные write/flush и их объём. Разделить
   demand, poll, bind и schedule в текущем startup.
   Обычный режим и CSV shape сохраняются. Exact
   build, trusted входы, несколько запусков по
   очереди; первый запуск без pre-read и немедленный
   повтор помечаются буквально. Перезапуск ОС,
   drop caches или изменение системных настроек
   не требуются. Никуда не относить старые 114 мс,
   если такой же выброс в новом захвате не повторился.

Самопроверка. Пробный кадр принадлежит только нашему
окну. Все Vulkan наработки в процессе и worker scope.
Сравнение не опирается на предполагаемый 120 Hz.
Неподдерживаемый или невалидный этап остаётся без
данных. Сборки, капабилити и точные измерения не
могут закрыть полный import, холодный старт или
целевой preset без соответствующего доказательства.

Нативный probe готовит `release_flight` · Sol / high
в `artifacts/native-presentation/probe`. Pinned ash
0.38 и windows-sys, минимальный rev3 ABI. Сборка и
физический запуск получают раздельные слоты.
`terrain_tiles` · Astra / high независимо подтвердил
владение native create_swapchain/present в wgpu-hal.
Raw init Bevy может расширить фичи device, но не
может добавить PresentId2 и timing PNext. Проверены
зависимости calibrated timestamps и отдельный ID2.
Полный timing queue может завершить сам present
ошибкой после потребления wait semaphore. Opt-in HAL
нужен только после истинных данных. См.
`artifacts/native-presentation/integration/REVIEW.md`.

Startup telemetry `19736fb` в `work/startup-texture-write-probe`,
отдельный `.worktrees/streaming-tracy`. Точные роли
demand/poll/bind/schedule и TraceFile под прежним
BufWriter. CSV shape/error order сохранены.
`front_projection_review` проверил ordinary cfg:
после раскрытия alias и удаления Tracy spans файл
побайтно равен baseline. requested_bytes — размер
аргумента, не подтверждение записи на диск.
`artifacts/startup-telemetry/PROTOCOL.md` фиксирует
хеши после измерения и первый запуск без pre-read
плюс immediate repeat. На `19736fb` прошли 171 workspace-тест,
отдельный тест записи с Tracy, форматирование и строгий Clippy
в обеих конфигурациях. Закреплённая release-сборка Tracy
готова с 18:04:58 UTC, SHA-256 `C93637EC81E1FC77949EB07D969A2C969CE90EC633389538E5FF63D509FC9ED6`.
Слот измерения остаётся последовательным.

Независимое ревью probe уточнило условия завершения: ответ
`VK_NOT_READY` до первого present допустим. Семафоры и swapchain
освобождаются после подтверждения present fences, включая случай
отклонённого present с поставленными в очередь операциями. При
анализе интервалы связываются только с кадрами подтверждённого окна,
геометрии и одного стабильного домена. Остальные записи пригодны
для отчёта о доступности отдельных этапов.

`standalone-fifo-01` закрыт без ошибок и watchdog. Windows
ограничила client, использован заявленный запасной 3408×1355
на DISPLAY1 3440×1440@120, 180 foreground sends. Записано
174 полных timing-ответа и 180 signaled retirement fences.
На всех 174 этап `FIRST_PIXEL_OUT` вернул 0, `FIRST_PIXEL_VISIBLE`
не объявлен, последние шесть ID остались без записей. Показ
и FPS этой пробой не измерены. Форк `wgpu-hal` пока не принят.
[Отчёт нативной пробы](NATIVE_PRESENTATION_EVIDENCE.md)

Точный Tracy-профиль `19736fb` завершил два полных горизонтальных
пролёта на 200k. Readiness основного вида 1,659/1,650 с, первый
readback 1,702/1,694 с, память с активным Tracy 872,586/870,125 MiB.
При первом запросе texture Update 0,192/0,168 мс, из них один
`File::write` в demand 0,074/0,076 мс. Все файловые записи сверены
с завершёнными CSV. Исторические 113,972 мс не повторились.
Состояние системного и shader кешей неизвестно. PresentMon пуст.
[Отчёт стартовой телеметрии](STARTUP_TELEMETRY_EVIDENCE.md)

## GPU-работа в записанном пролёте

Предыдущий этап — прогресс. `0e08f78` фиксирует два
пролёта на `19736fb` и отрицательный результат для
pixel-out в Vulkan. Длительность GPU на текущем
горизонтальном маршруте остаётся отдельным условием
приёмки. Приоритет — извлечь доказательство из
сохранённых трасс до новой сборки или запуска viewer.

1. Закреплённый `tracy-csvexport` 0.14.1 поддерживает
   `--gpu`. В Bevy 0.20.1 `tracing-tracy` добавляет
   `RenderDiagnosticsPlugin` при создании renderer.
   Проверяем исходник источников timestamps, данные
   обоих архивов, имена и полноту GPU-контекстов.
2. Для кадрового диапазона нужны однозначные связи
   с render frame и маршрутом. Вложенные spans нельзя
   суммировать. Связь через исправленный clock offset,
   порядок или coverage используем лишь с проверяемым
   инвариантом. Иначе публикуем измерения отдельных
   проходов. Если целой GPU-границы нет, следующий
   шаг — один внешний GPU timestamp span на штатной
   отправке viewer с минимальной диагностикой.
3. В соседнем read-only направлении сверяем варианты
   восстановления PresentMon по закреплённому исходнику
   и доступным логам. Нужен новый проверяемый признак,
   чтобы оправдать контроль. Системные настройки,
   посторонние процессы и сбор глобальных трасс в этот
   этап не входят.

Самопроверка. Известны точные source/binary и две
трассы, 3341/3340 сопоставленных Update, poses и стартовые
readback. Проходы GPU, длительность CPU, интервалы
показа и отсутствие данных обозначаются своими метриками.
Как прежде, физическая приёмка и полный импорт остаются
на исходных критериях.

Экспорт обоих архивов дал 33 105/33 059 положительных
GPU-зон, но полная граница кадра отсутствует. Bevy
0.20.1 записывает события Tracy при чтении query buffer
и сам указывает отсутствие CPU-связи с отправкой.
Дальнейший план проверен по Bevy `renderer/render_context.rs`,
`bevy_core_pipeline::CorePipelinePlugin` и существующему
`TerrainFlightRoute`. Команды в `PendingCommandBuffers`
сохраняют порядок при параллельном finish. Сам `CorePipeline`
публикует их в `RenderGraphSystems::Submit`.

1. Под `profiling.gpu_frame_timing` подключить только
   terrain-flight. Два timestamps охватывают очередь
   команд до/после `RenderGraph` Render, с чтением перед
   следующим использованием фиксированного staging slot.
   Нет лишнего submit, wait-for-device-idle или блокирующего
   чтения на кадровых потоках. Снимок содержит присвоенный recorder
   ordinal, извлечённый после записи той же строки `flight.csv`.
   Сам `flight.csv` и существующий preset сохраняют формат.
2. Оракул отбрасывает неверные единицы и кадры без данных,
   проверяет обе границы, идентичность ordinal, уникальность,
   покрытие, startup/движение/поворот и завершение. Учитывает
   пропуски и хвост. Отдельно назвать работу вне bracket
   (например, submit screenshot и автоматические upload copies)
   и общее фактическое время показа. Граница GPU не
   подменяет интервал показа.
3. Проверка конфига и lifetime: тест с явным флагом и без
   него, запуск на точном commit, тот же 200k горизонтальный
   preset и те же контрольные позы/readback. Рядом обычный
   прогон без flag для оценки влияния инструмента. Фиксируем
   p95/p99/max и >8,33/16,67 мс CPU и GPU по своим областям.

Использованы Ghost of Tsushima, стр. 72, 74, 76 (terrain,
GPU culling, трава), и The Visibility Buffer, стр. 5–10
(границы геометрии/shading, разная нагрузка в разных сценах).
Их числа и алгоритмы не подставляются в оракул.

Archive: `main_opaque_pass_3d` p95 2,590 мс в обоих
пролётах. `per_view_shadow_pass` p95 0,816/0,814 мс,
максимум 5,480/5,495 мс. Все 18/17 shadow-интервалов
выше 4 мс были на старте по шкале Tracy. Результаты
отдельных проходов пересчитаны из сырых TSV независимо.
[Архив GPU-проходов](GPU_RENDER_TIMING_EVIDENCE.md)

Read-only PresentMon: для положительных и пустых архивов
совпадают бинарник 2.6.0, категория предупреждения SeDebug
и обычное завершение. Effective Performance Log Users true,
provider manifests доступны. Счётчики разных стадий могут
различить доставку ETW, реконструкцию present и вывод CSV.
Стоковый PID-фильтр находится на стороне consumer.
См. `artifacts/gpu-frame-evidence/presentmon-review.md`.

`terrain_tiles` · Astra / high реализует scope в отдельном
`.worktrees/release-flight`, `work/gpu-rendergraph-timing`.
`release_flight` · Sol / high ведёт независимый оракул и
обычную native-пару после точной сборки. Других GPU
процессов для проекта нет.

`2a12e1d` прошёл fmt, оба профильных теста, 90 viewer unit
tests и строгий Clippy с Tracy и без него. Независимое ревью
подтвердило порядок команд и время жизни staging buffers.
Оракул проверен на архивном route и отрицательных примерах.
Пропуски до отправки, неподдержанные timestamps, незавершённый
хвост и отсутствие sidecar при выключенной опции различаются.
Сборка обычного release в сессии 30513.

CPU wall в двух архивных Tracy захватах: 3271/3277 moving
строк, медиана `prepare_windows` 9,692/9,656 мс, submit
4,005/3,981 мс (включая parallel encoder finish), present
0,088/0,089 мс. Для этой атрибуции не суммировались вложенные
интервалы. Отдельных времён fence и acquire внутри `prepare_windows`
в архивах нет. [Отчёт](GPU_RENDER_TIMING_EVIDENCE.md)

Нативная `matrix-2a12e1d-pair-1` закрылась 18:37:21Z.
Оба полных круга exact release и одинаковый preset, кроме
нового поля. 3340 GPU-интервалов из 3341 отправленных,
единственный `pending_at_exit` — строка 3341. В движении в
окне без краёв 3179/3179, p95/p99/max 3,927/4,174/4,439 мс,
не было >8,33 мс. Из 37 интервалов старта до readiness 20
превысили 8,33 мс. CPU recorder p95 off/on 17,558/17,487 мс.
Три GPU readback побайтно совпали, хеши пересчитаны независимо.
Peak WS по ОС 719,496 и 725,820 MiB. PresentMon в этой паре
не запускался. 173 обычных workspace/all-targets теста на
том же `2a12e1d` прошли, все процессы закрыты.
[Отчёт RenderGraph](GPU_RENDER_TIMING_EVIDENCE.md)

## Время ожидания Vulkan acquisition

Предыдущий этап — прогресс. На `7211b46` осталась точная
реализация `2a12e1d`, GPU p95 3,927 мс на 3179 moving кадрах,
CPU recorder p95 около 17,5 мс. Архив Tracy указывает на
две непересекающиеся части Render: `prepare_windows` и
параллельный finish буферов команд. Показ и причина ожидания
всё ещё открыты.

1. В `wgpu-hal` 30.0.2 `Device::wait` уже покрывает
   защиту повторного использования acquire semaphore перед
   `vkAcquireNextImageKHR`. `wgpu-core` оборачивает путь
   в `Surface::get_current_texture`. Bevy включает
   `profiling/profile-with-tracing`, макрос создаёт INFO span.
   Прежний launcher подавлял эти уровни у wgpu. Первая проба
   использует тот же route, включённый Tracy и только нужные
   target-фильтры в окружении дочернего процесса.
2. У Windows есть отдельное `vkWaitForFences` после
   `vkAcquireNextImageKHR`. Существующий acquire span это
   ожидание не покрывает. Сумма двух известных дочерних
   интервалов и остаток проверяются внутри одного surface
   acquire на том же потоке. Если значительный остаток
   стабилен, следующий пробный бинарник добавит именно
   wait/reset timestamps в локальном `wgpu-hal` 30.0.2.
   Такой патч временный и меняет только наблюдение.
   Старое управление fence, semaphore, очередь и present mode
   сохраняются. [Причина Windows fence](https://github.com/gfx-rs/wgpu/issues/8310)
3. Нужны source/binary/pack, штатное закрытие, прежние
   coverage и GPU readbacks, на moving frames — однозначное
   сопоставление с recorder и конкретными render scopes.
   Публикуем распределения по отдельным wait/acquire/остатку
   и корректные счётчики пропусков. Произвольное вычитание
   перцентилей и вывод о FPS по длительности ожидания
   исключены. События вне `prepare_windows` считаются отдельно.

Самопроверка. Этот контроль воспроизводит штатный FIFO
на текущем дисплее и не затрагивает настройки ОС или
пресет. Сначала пробуем готовую инструментовку. Если
какой-либо Vulkan этап остаётся ненаблюдаемым, в отчёте
он остаётся отдельным неизвестным. Полнота мира и физический
показ остаются исходными критериями.

Независимый расчёт по прежнему clear-only `standalone-fifo-01`
на 115 интервалах ID 60–174 (3408×1355) даёт медиану
16,992 мс между началами `vkQueuePresentKHR` и 0,079 мс
в самом вызове. Типичный промежуток от возврата до отметки
следующего submit 16,877 мс включает ожидания и подготовку.
Это QPC на другом swapchain. Он не локализует стоимость внутри
acquire и не связывается с FPS Mundus.

`terrain_tiles` · Astra / high собирает точный Tracy release
`7211b46` в `.worktrees/streaming-tracy`, сессия 77648.
`release_flight` · Sol / high готовит захват и независимый join.
`front_projection_review` · Sol / high проверяет исходник Vulkan
и допустимую границу временного instrumentation patch.

Обычный pinned HAL, точный Tracy `7211b46` с бинарником
`61246ee58492af46e0b74cf2d78dc591432e4c882b9ef7cd2110fab177507bb0`.
Сессия 21046, stage A закрыт 18:50:29.919Z, viewer и collector
exit 0, 57,164 с. Фильтр дочернего процесса показал 3335 состояний
`Surface::get_current_texture` и 3335 raw acquire. Независимый
просмотр 3120 same-thread вложений в 2–54 с даёт медианы
9,400322 мс снаружи, 0,008450 мс submission wait и 0,002190 мс
raw acquire. Медиана остатка на тех же кадрах 9,388522 мс.
Порог 2 мс для диагностического stage B подтверждён. Причина
остатка появится в журнале после прямого измерения, если оно
успешно подтверждено строгим join.

Временный `artifacts/acquire-timing/local-hal` проверен против
85 файлов закреплённого архива. Изменяется только `native.rs`,
патч `f29e36f29029b6cdec788b300d3793f64464d2cf2ba2722976e3afca88f2b78e`.
Новые spans ограничены Windows `vkWaitForFences` и `vkResetFences`
после acquire, код ожидания прежний. Cargo `paths` override
не попадает в production. 420 package/version/feature/edge
на Windows совпали, заменён только source ID `wgpu-hal`.
Stage B разрешён на сборку после закрытия stage A.

При подтверждении долгого post-acquire wait полезен один
диагностический DX12 проход. Он использует тот же обычный
проверенный `2a12e1d`, 200k, 3440×1440, FIFO, camera path,
параметры GPU timing и memory capture, что уже вылетали на Vulkan.
Меняется только backend в окружении дочернего viewer. Проверяем
реальный adapter/backend, world topology, readback poses и видимый
RGB delta, который заранее не считаем нулевым для двух API.
Цель — увидеть, воспроизводится ли cadence вне Vulkan path,
без вывода о причинности на одном прогоне или о физическом FPS.

Stage B с `46666e9c…f14f43c`, сессия 86387, закрыт
18:57:45.438Z. Пины и post-hashes прошли. На 3168/3172
steady rows четыре дочерних span строго вложены. Windows
`vkWaitForFences` 9,640/13,428/14,082 мс p50/p95/p99 и
99,74% суммарного wall времени surface acquire. Остаток
0,0124/0,0137/0,0155 мс. Reset около 0,0011 мс по медиане.
Три контрольных PNG обоих Vulkan прогонов совпали побайтно.
Причина задержки внутри драйвера/композитора не измерена.
[Отчёт Vulkan acquisition](VULKAN_ACQUIRE_TIMING_EVIDENCE.md)

DX12 контроль передан `front_projection_review` · Sol / high,
сессия 20901, исходный бинарник `2a12e1d`. GPU слот только у
этого прогона, stock и patched Tracy полностью закрыты.

DX12 в сессии 20901 закрыт 19:00:40.711Z, exit 0, wall
59,525 с. Exact `2a12e1d` и исходный Vulkan timing-on preset,
child WGPU_BACKEND=dx12. Все 3517 GPU-records сопоставлены,
3170/3170 steady. CPU recorder p95 17,481 мс, против 17,487
на Vulkan. GPU p95 5,196 против 3,927 мс, обе steady выборки
целиком ≤8,33 мс. Main startup ready 4,416 с вместо 1,452,
peak WS 1243,281 вместо 725,820 MiB. Ровно один прогон для
каждого состояния, кэши не измерялись. Движущиеся readback
почти совпали. Startup 157 120 пикселей с Δ≥4 из 4 953 600,
поза и 9/9 ближних terrain подтверждены. `terrain_flight` ставит
первый readback сразу при этих условиях. У callback остались
разные резервы terrain и разное число `material_main` событий.
Они не определяют причину визуальной разницы и не подтверждают
полностью устоявшееся состояние стартового кадра.
Переход на DX12 по этой паре не обоснован. Показ отсутствует,
локальный диагностический override не вошёл в runtime.
[Отчёт и provenance](VULKAN_ACQUIRE_TIMING_EVIDENCE.md)

## Полное покрытие стартовой камеры

Предыдущий этап — прогресс. `e3615e2` локализовал wait Vulkan
и подтвердил похожий recorder cadence на DX12. Стартовая
разница выявила конкретный пробел START: `startup_ready`
сегодня означает первый готовый room и ближний terrain.
В Vulkan архиве `2a12e1d` первая сетка overview из одной
плитки опубликована в frame 37. Точный cut неподвижной
камеры требует 97 ключей начиная с 38 и до движения не
публикуется. На первом readback требуются 96 texture IDs,
а до callback привязано 11. Эта точка измеряет coarse start.

В `profiling.startup_coverage` добавляется диагностический режим
terrain-flight. Он сохраняет время первого coarse readback и
удерживает камеру перед первым leg. Одна и та же текущая проекция
задаёт конечный набор обязательных ресурсов. Переход к движению
разрешён после отдельного подтверждения target и его readback.
Существующие скрипты и CSV обычного режима продолжают работать.

1. Terrain: готовые near core страницы и опубликованный точный
   cut существующей LOD-политики для позиции, включая stitch keys
   и владение level-0 видимыми страницами. Первый bootstrap root
   сам по себе недостаточен. Компенсирующий GPU limit и deliberate
   disabled overview описываются в отчёте по их действительному
   режиму. Мелкая трава и opportunistic near fine вне обязательного cut.
2. Geometry: все current main mesh demands имеют GPU-confirmed
   выбранный LOD не грубее требуемого, physical draws используют
   тот же идентификатор. Для native grouping проверяются
   instance buffer и число инстансов текущей геометрии. Назначение
   грубого fallback и прошлое `Stream::ready` не заменяют этот факт.
3. Materials: точные main mip demands из существующего планировщика,
   актуальный GPU image и реальные основные material handles для
   каждого такого слота. Более детальный резидент подходит.
   В render мире подтверждаем точную extracted пару material/image
   после подготовки актуального поколения, без принятия старого
   записи по одному material ID. Это состояние подготовки, оно
   сверяется с последующим readback удержанной камеры.
4. Диагностический output хранит coarse/target этапы, список или
   счётчики обязательных и подтверждённых ресурсов и явную причину
   ограниченной готовности/тайм-аута. Budget hold, пустая обязательная
   привязка и старая generation не проходят. Не удерживаем стримеры
   в ожидании проверки, они обновляются обычным путём.

Проверка. Негативы: bootstrap без target overview, грубый
mesh/mip, забытая привязка или старое render-поколение при готовом
GPU image. Positive: staged оригинальный 200k pack, 3440×1440
Vulkan FIFO и те же бюджеты. Сверить точную projection и terrain
keys, признаки late загрузки, обе startup картинки, после release
позу и полный исходный route. Если текущий preset не достигает
целевого состояния, это результат измерения. Порог 5/15 с и
cache qualifiers остаются исходными.

Самопроверка. Проекция и mip/LOD вычисляются существующим runtime,
новая метрика downstream. Бюджеты остаются ограничителями
admission. Счётчики работают только до начала движения в режиме
замера. Отдельно проверяется target относительно конкретного
prepared frame. Это локальная camera coverage на авторском pack.

Из материалов использованы Horizon Zero Dawn, PDF стр. 19, 29,
33 (отдельные граф и асинхронная активация), и Ghost of Tsushima,
стр. 89–93 (явные mip ranges и manifests). Числа из докладов
не задают требования Mundus.

Два прежних snapshot имеют один набор из 96 main texture
requests. Распределение mip 1/2/3/4/5 равно 7/7/19/47/16,
суммарный логический tail 3 751 808 B против GPU лимита
12 MiB, верхняя граница одного read 349 524 B. По старому
CSV до первого callback наблюдаются 11/96 Vulkan и 69/96 DX12
достаточных текущих привязок. Эти строки не заменяют новый
proof точных material/image ID. См.
`artifacts/startup-readiness/TEXTURE_AUDIT.md` и `GEOMETRY_AUDIT.md`.

`terrain_tiles` · Astra / high пишет typed geometry/terrain
наблюдения в `.worktrees/release-flight`.
`terrain_overview_runtime` · Astra / high ведёт route, texture
и render acknowledgement в `.worktrees/streaming-tracy`.
Две ветки от `e3615e2`, метрика opt-in. `release_flight` · Sol / high
готовит независимое вычисление 97 ключей и оракул из pack и трассы.
Native слоты пока не заняты.

Geometry `4251749` прошла два focused теста actual fixture:
LOD fallback/неверный draw handle и bootstrap → held → refined
→ пропавший owner. В diagnostic worktree она собрана как `26f340a`.
Ревью route draft выявило необходимость подтверждать именно
кадр `ScreenshotCaptured`. В текущем плане у Screenshot entity
есть одноразовый ticket на реально извлечённом `Add<Capturing>`.
Receipt из Render после PrepareBindGroups и до RenderGraph
проверяет эту же generation и `FrameCount`. Callback и следующий
Update удерживают exact позу. Таймер первого ready отделён
от планирования target screenshot и записи coarse PNG.

Чистый релиз `2a67855`, SHA `182E1A3B…388CD8A0`, 179
workspace tests, fmt, strict ordinary и Tracy Clippy. Нативная
пара сессии 87993 закрыта 19:28:31.245Z, оба viewer exit 0.
Обычный route ничего не добавил к старым файлам. Включённый
режим удержал позу до target, потом обе руки закончили 58
колонок в каждом направлении. Три общих PNG побайтно совпали.
Эксперимент подтвердил 97/97 exact terrain owners и 96/96 mip с
полными текущими привязками. Target ready 5,737 с, pixels 5,804 с.
Последним событием обязательного набора был bind `paint-000095`
на 291 строке, после terrain cut 2,330 с и нужных LOD 1,061 с.
Кэши остаются без подтверждения. Принятый readback frame 293,
generation 101. Никакие пресеты и критерии не менялись.
[Доказательство startup](STARTUP_COVERAGE_EVIDENCE.md)

## Перекрытие чтения текстур и подготовки GPU

Предыдущий этап — прогресс. `34198d5` подтвердил START
для удержанной камеры на `2a67855`. Terrain cut и LOD готовы
к 2,330 с, последняя обязательная mip привязана к 5,705 с.
При бюджете GPU 12 MiB все 96 нужных tails занимают
3 751 808 B. В старом `Option<Job>` каждый чтение, upload и
публикация идут последовательно через одну пару расписаний.
В одно время готовится только один слот даже без budget hold.

1. Используем существующие VFS range read, IoTaskPool и
   Bevy GPU observation. Два ограниченных участка — один read
   и один upload. Результат чтения остаётся в одном read slot,
   пока upload занят. После GPU ack публикуется не более одной
   текстуры за Update. Учитываются resident, retired, read
   reservation и upload reservation без двойного счёта.
   Read budget ограничивает весь pending range, в том числе
   CPU данные, дожидающиеся слота upload.
2. Read-ahead допускается для следующего слота по прежнему
   main-перед-portal/extent порядку, только для полного
   требуемого mip и при оставшемся бюджете. Слот в работе
   не запрашивается дважды. Если первая следующая работа не
   помещается, ждём прежний upload и используем исходный
   admission/fallback. Дополнительная занятость не порождает
   speculative `budget_hold` или ухудшение mip. При отключении
   параметра `texture_read_ahead` работает исходная
   последовательность; кандидат проверяется с default true.
3. Смена/исчезновение demand делает staged работу stale,
   даже если прежний demand потом вернулся. Stale read
   учитывается до завершения и отбрасывается, stale upload
   удерживает GPU резерв до подтверждённого release. `settled`
   и `released` включают оба участка. CSV формат сохраняется,
   порядок событий между независимыми слотами может расходиться.

Верификация. Фокусные тесты отрицательных состояний — двойной
admission одного слота, непомещающееся спекулятивное чтение,
stale с изменением demand при двух занятых участках, сумма
резервов во время замены и release. Одно и то же release
выполняет normal 3440/200k hold-and-flight с обоими режимами
при одинаковых mip/LOD, coverage и бюджетах. Два парных порядка
on/off и off/on, без явного pack pre-read до пары, cache state
обозначается буквально. Сверяем reference startup cut, 96 mip,
пики GPU/RAM, число фактических overlap, движущуюся камеру,
late events и целевые снимки. Отдельно повторяем действующий
Portal Lab с churn main/portal на той же реализации.

Самопроверка. Диагностическая readiness не меняется и остаётся
отдельным наблюдением. Улучшение зависит от фактических времени
и бюджета, а не снижения требований, удаления GPU ack или ложной
метки warm. Ускорение должно подтверждаться обычным viewer,
не количеством jobs или упрощённым unit тестом. Источник по
асинхронному графу — Horizon Zero Dawn PDF стр. 19, а native
пулы и ограничения остаются из фактического кода Mundus.

Read-only реконструкция старой native трассы: 96 однотипных
цепочек request(r) → read(r+1) → GPU ready(r+2) → material(r+3).
Следующий request записан на строке bind предыдущего. Старый
request→material p50/p95 50,156/51,991 мс по recorder stamps.
Требования 3 751 808 logical B, payload VFS 4 849 536 B из-за
покрытия проверяемых диапазонов. На прежнем графике выборка
даёт возможность убрать примерно 95 Updates при той же GPU
задержке. Это оценка для проверки, ещё без новой трассы.

`terrain_overview_runtime` · Astra / high пишет реализацию
в `.worktrees/streaming-tracy`. `terrain_tiles` · Astra / high
проверяет bounded overlap в штатном Portal Lab verifier в
`.worktrees/release-flight`. `front_projection_review` · Sol / high
ведёт независимый baseline и ревью. `release_flight` · Sol / high
готовит startup A/B и полную сверку дискретных request lifetimes.

Ревью выявило условие сохранения приоритета. Пока upload
закрывает тот же запрос по mip, его можно миновать в порядке.
Если запрос сменился и правильного резидента ещё нет, эта
запись остаётся границей выбора. Нельзя опередить её более
низким, в частности portal, read. Выбранный ранее read,
который всё ещё нужен после смены другого слота, остаётся
обычной уже начатой работой.

Runtime `d720d06` прошёл 185 обычных workspace/all-targets,
fmt, strict Clippy с Tracy и без него и focused проверку
stale/limited main перед portal. Независимый расчёт запасов
проверил 11 244 возможных состояния, включая 8773 допустимых
overlap. Нарушений terminal spare нет при commit или discard.
Verifier `9cf6ca0` сверяет очереди на 13 архивных Portal Lab
логах, двух базовых 200k и пяти malformed controls. Exact
совместный `e39e8d7` собирается в CPU сессии 61437.

Exact release `e39e8d7`, SHA `7E9E06CB…B8A9895A` прошёл
185 workspace тестов, 2 Python tests, fmt и strict Clippy в
двух режимах. Сборка закрыта 19:44:17Z. Обе native пары закрылись
19:46:56Z и 19:50:08Z, оба exit code 0 и post-hash pack.
Read-ahead target ready 4,270/4,145 с, pixels 4,338/4,212 с
против 5,824/5,810 с off. On даёт 95 startup overlaps в обеих.
Все четыре target и полётные PNG совпали. Пик текстурного GPU
8 415 824 on / 8 421 288 off B, read 1 398 100 B. В движении
прочитано примерно на 4,7 MB больше за полный маршрут и стало
больше stale; оба лога прослеживают discards до release. На одном
бинарнике CPU recorder p95 отличается менее чем на 0,14 мс.
Показ не измерялся, состояние кэшей неизвестно.
[Замеры read-ahead](TEXTURE_READ_AHEAD_EVIDENCE.md)

Portal Lab smoke на exact `e39e8d7` прошёл normal и limited.
Оба прошли courtyard → observatory → courtyard, 22 readback,
stale/retry и общий mosaic, release всех observatory-only images.
Normal дал overlap `solar` с upload `mosaic`; limited не
спекулировал, пики 109 224/110 000 GPU B и 87 380/90 000 read B.
На выходе обе стадии и retired пусты, сессия 72010 закрыта.

Для повторного editor round trip на этом же commit используем
фактически полученный normal PNG и receipt как packed baseline.
Cooker собирается из того же дерева. Старый оракул сравнивает
live brush/undo/redo/save, неизменность исходных записей и
live-vs-cooked PNG с новой копии автономного авторского corpus.
Никаких изменений в авторских данных основного checkout.

Editor `e39e8d7` завершён. Сессия 98796 закрылась с кодом 0,
все viewer/cooker процессы закрыты. Brush прошла undo/redo
и Save в V7 (109 overrides). Packed baseline совпал с live-before,
edited cooked совпал с live-after побайтно. Проверены два
изменённых pages, 13 seam samples и семь точных краёв. Исходные
записи совпали с preflight. `texture_read_ahead` принят включённым
по умолчанию с измеренным увеличением VFS traffic около 4,7 MB
на полный 200k маршрут и явным контролем отключения.

### Pack и loose на одном 200k корпусе

Цель — проверить PACK и измерить пользовательский старт и движение для двух
backend общего VFS на `e39e8d7`. Обычный release и сценарий у горизонта из
предыдущего доказательства, одинаковые JSON, route, вид, лимиты и texture
read-ahead. Меняется единственный вход VFS. Стенд сохраняет действующие
Vulkan, FIFO, 3440×1440, 120 Hz и 60/75 м/с.

Перед viewer независимый потоковый сверщик сравнивает весь namespace loose
с ключами опубликованного индекса, длины и фактические payload bytes
(включая файлы за маршрутом). При расхождении работаем в отдельном временном
каталоге, с повторной проверкой producer и схемы. Исходный корпус сохраняется.

Пары pack → loose и loose → pack. Перед каждым viewer отдельный явный
буферизированный проход по всем файлам только этого backend с записью
размеров, времени и числа файлов. Фиксируем размер свободной памяти, исходные
хеши либо проверяем их после последнего запуска, и интервал от прогрева до
launch. У каждого renderer свой чистый процесс. Резидентность отдельных
страниц OS, физическое чтение устройства и состояние shader cache остаются
неизмеренными. Порог cold сохраняет статус OPEN до отдельного доказательства.
Никакой массовой очистки файлового кеша, смены системных настроек или прав.

Приёмка прогона: exact binary SHA, один конфиг, обе стороны VFS подтверждены
входным путём, независимый pose oracle и полный target startup oracle проходят
в каждой из четырёх сессий, PNG startup-target и обеих legs совпадают
побайтно. Собрать время от Process.Start, первое coarse и полный target,
p50/p95/p99 wall frame на движении и working set/commit memory. Из aligned
range ledger по доступным подсистемам вывести logical и VFS payload bytes
и повторные запросы. Для одного и того же запроса сравниваем усиление
у loose и pack. Суммы по маршруту могут отражать разные решения
асинхронного планировщика. Отдельно записать объём индекса, число файлов,
покрытие счётчиков и доступные характеристики декодирования. p95 wall
помечать как наблюдаемое приложение. При сбое сохраняем логи и причину.

Самопроверка перед запуском: парный дизайн разворачивает порядок, равенство
данных проверяется вне runtime и охватывает все ключи, проверка пикселей
не зависит от timing, а измерители не подменяют cold, physical I/O или
displayed FPS. Стартовый критерий не сокращается до coarse. Сценарий
проверяет renderer и VFS на авторском масштабе, полная импортная приёмка открыта.


### Открытие одного ресурса для проверки размера и чтения диапазона

В `residency::read_range` один job проходит два независимых VFS lookup:
`resource_len` открывает файл и возвращает размер, затем
`read_range_measured` открывает его повторно. Между операциями live loose
может представить другой файл. Обычный cooked pack тоже платит за два
открытия shard. Слайды 45–49, 55–57 локального доклада *Streaming the world
of Horizon Zero Dawn* описывают постоянные handles для shipped pack
и отдельную loose загрузку для итераций. Сейчас устраняем гарантированный
дубликат. Срок жизни открытых shard handles стоит проверять отдельно.

Вариант с публичным дескриптором расширяет поверхность VFS без другого
потребителя. Выбран метод VFS для выдачи range и счётчиков при известной
полной длине ресурса. Один private `Resource` одного winning mount
применяет проверку длины и VFS range/checksum. Переиспользовать существующую
проверку длины для `copy_exact_to` при простом локальном контракте.
Текущие публичные операции и pack format сохраняются. Проверка
зарезервированных байтов остаётся в общем viewer helper.

Самопроверка: layer precedence и ошибка проверки длины не ведут к
fallback. При длине, не равной записанной в product index, диапазон,
который иначе можно прочитать, отклоняется. При точной длине сохраняются
точные байты, accounting для packed и loose и существующие ошибки диапазона.
Тесты фиксируют оба backend и wrong-length на winning override. Число
lookup видно в диффе. Отдельная установка эксперимента нужна для любой
оценки ускорения. Эту ветку не смешиваем с A/B backend на `e39e8d7`.


Отдельный аудит cold-mode подтвердил, что QueryWorkingSetEx описывает
виртуальные страницы процесса, а VFS сейчас читает обычными файловыми
дескрипторами. Данные Cache Manager по запросам pack из него не получить.
WPR уже вернул `0x80070005` для DiskIO.Light и FileIO.Light, нового
системного сеанса не запускали.
[Working set](https://learn.microsoft.com/en-us/windows/win32/api/psapi/nf-psapi-queryworkingsetex)
· [Правила ETW](https://learn.microsoft.com/en-us/windows/win32/etw/configuring-and-starting-a-systemtraceprovider-session)

FILE_FLAG_NO_BUFFERING применим для отдельного воспроизведения shard
reads. Диагностика меняет I/O-путь: выравниваются абсолютные offsets,
размеры и буфер, последняя sector read может закончиться у EOF.
Состояние metadata, shader cache и device cache из такого эксперимента
неизвестно. Для реального первого запуска нужен loss-checked File I/O
и Disk I/O с корреляцией pack-file lifetime через readback. Для оценки
эффекта явной подготовки пригоден отдельный эксперимент с новой копией
после `robocopy /J /NOOFFLOAD` и с повторным buffered pre-read той же копии.
Новая копия сама по себе не подтверждает фактические cache misses.
[File buffering](https://learn.microsoft.com/en-us/windows/win32/fileio/file-buffering)
· [Robocopy](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/robocopy)

Независимый сверщик `terrain_tiles` прочитал все extents и loose файлы.
Совпали 9 657 ключей и 193 453 324 B в каждом дереве. Оба логических
manifest имеют SHA-256
`8a5f0f1a76015842e65f2b159d4de1984820f6265f2042f6a45a9d1029bb6e1a`.
Двенадцать shards покрыты без пересечений, пропусков или хвостов.
`active.idx` занимает 1 292 235 B. На приватной копии три контроля
отвергли изменение одного байта, недостающий и лишний ключи вне маршрута.
Команда закрылась с кодом 0 за 45,355 с. Артефакты находятся в
`artifacts/pack-loose-integrity/corpus-200000`.

Кандидат `41f61aa8` готов в `.worktrees/terrain-overview-runtime`.
Проверки Cargo запланированы после четырёх обычных GPU-сессий.

Обе пары `e39e8d7` закрылись. Четыре viewer PID 22292, 17452,
29800 и 12384 завершились с кодом 0. Полный стартовый и оба
движущихся кадра совпали во всех четырёх arms. Консервативная
верхняя граница времени GPU readback от создания процесса
4,431–4,498 с. Направление небольшой разницы меняется с порядком
запусков, интервалы перекрываются. Сырые пары и сводка
`artifacts/pack-loose-runtime/e39e8d7-comparison.json` сохранены.
Первая проверка отвергла 0,66 мс между двумя штампами coarse-ready.
Предварительный штамп sidecar и следующий CSV относятся к одному
Update и разделены записью sidecar. Исправление проверяет порядок
и границы Update, обе версии verifier сохранены.

Независимое ревью `41f61aa8` подтвердило один winning resource,
error precedence, отсутствие fallback после mismatch и сохранение
проверок pack. Cargo на чистом дереве начался после закрытия
последней native сессии в 20:11:48.750Z.

Тот же `41f61aa8` прошёл fmt, 186 тестов workspace/all-targets,
строгий Clippy ordinary/Tracy и locked offline release viewer/cook.
SHA-256 viewer
`CCD10F2FAA3CF886D70519EF8613253DD7BD1E4AA5ADC3DE62AA7263C37233EC`.
Штатный и тесный Portal Lab прошли обе стороны. Все 44 PNG совпали
с соответствующими `e39e8d7`. Replay подтвердил пустые read/upload/retired
на завершении, тесный режим удержал резерв 109 224/110 000 GPU B
и 87 380/90 000 read B. Обе сессии закрылись в 20:17:16.662Z.
Логи и receipts в `artifacts/checked-range-open`. Код интегрирован
fast-forward. Измерения pack/loose принадлежат `e39e8d7`. Влияние
однократного открытия файла на время работы отдельно не измерялось.


## Первый запуск отдельной копии и длительный маршрут на текущем release

Предыдущий turn дал наблюдаемое продвижение: `fdc6a90` содержит A/B
pack и loose со сверкой всех ключей, `41f61aa8` устраняет двойное
открытие и прошёл Portal Lab. Проверяем актуальные viewer и cooker
`41f61aa8b23cfd5bd8ceb03876e074d0bc4da8af` из frozen receipt.

Обычный Vulkan FIFO, 3440×1440, 120 Hz, настройки покрытия и 200k
авторский мир как в закрытом A/B. Сделать одну новую копию pack на
том же томе через обычный `robocopy /J /NOOFFLOAD`, без перезаписи
активного набора. Включить `active.idx`, 12 sealed shards и требуемый
`catalog.lock`. Файловые имена, размеры, режим тома и copy command
фиксируются до viewer без чтения payload новой копии. Первый процесс
открывает копию обычным способом. Следующий процесс использует ровно
тот же путь после явного buffered read/hash всех index/shards.
Записать время между копированием и запуском, между pre-read и запуском,
оба process-to-coarse и process-to-target brackets, память и route.
Перед вторым arm и после последнего проверяем целостность целевого
дерева по независимым SHA. Для первой сессии доказуемо отсутствие
предварительного чтения файла самим harness. Реальная резидентность
Windows, дисковые чтения, shader cache остаются отдельными вопросами.
Старое ограничение WPR и план подтверждения physical file/disk
correlation сохранены. [Robocopy](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/robocopy)

Длительный прогон на том же frozen binary после явной подготовки:
6 кругов, 12 плеч, 60/75 м/с, >300 с движения после полного readback.
Обычное окно и штатные бюджеты. Сверить карту через строгий startup
oracle для начального состояния, все границы и checkpoint poses,
траекторию, texture/mesh/terrain lifetimes и резервы, memory samples
и frame wall за всё движение и по кругу. Отдельно проверить тренд
working set после первых кругов и отсутствие роста живых резервов.
Старый one-lap oracle нельзя выдать за проверку всего многокругового
маршрута. Сравнение первого старта и прогретого делается на двух
однокруговых arms. Снимки полного старта и первого круга везде exact.

Самопроверка: у пары одинаковый бинарник и путь; нужна post-hash и
независимая проверка полного target, startup clock включает VFS mount.
Fresh copy не переименовывается в cold. Длительность
меряется от первого движения, не от создания процесса. Для кадров
требуется actual output measurement, recorder wall помечается отдельно.

## Диагностика обновления итогового изображения

Текущие Vulkan first-pixel timestamps равны нулю, а PresentMon ранее
не вернул строки. Рассматриваем внешний малый Windows monitor probe
через Desktop Duplication. `LastPresentTime` является QPC отметкой
изменения desktop image. `AccumulatedFrames` помечает пропуски доступа
между sample, mouse-only update имеет нулевую отметку изображения.
Для атрибуции нужен точный foreground PID/HWND, участок внутри его
client area на том же физическом output и проверка реально меняющихся
пикселей при движении. Никаких сохранённых скриншотов рабочего стола,
изменения настроек или прав. Малый независимый positive control
должен давать известные изменения; статический клиент и потеря
foreground обязаны исключить ложные samples. Отдельный отчёт
о sample loss, QPC и влиянии collector. Эти данные характеризуют
обновление desktop image, физический scanout требует другого источника.
DXGI swapchain statistics на DirectX проверяем отдельно, если
external probe не даёт пригодных данных.
[DXGI frame info](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/ns-dxgi1_2-dxgi_outdupl_frame_info)
· [Swapchain statistics](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/nf-dxgi-idxgiswapchain-getframestatistics)


## Editor round trip на актуальном release

Использовать `41f61aa8` frozen ordinary viewer/cooker и точный
test executable из его workspace receipt. На реальном egui
panel проверить выбор и move/undo/redo у `portal-jamb-west`,
отдельный выбор и сохранённый перенос `sculpture-west` на 0,5 м,
Height/Smooth/Paint по обе стороны terrain seam, Save и reopen.
Слой экспортируется из теста отдельно, исходные файлы неизменны.
На свежем приватном pack сначала обычный baseline cook с product
cache, затем incremental cook этого же pack со слоем и повтор
без изменений. Сохранить статистику rebuilt/reused и published payload.

Для нового процесса editor/reopen проверить тот же файл слоя и
реальное содержимое pose/terrain. Затем обычный viewer из
incremental pack подтверждает placement identity/transform через
mesh lifecycle и readback, terrain seam через независимый verifier,
и ожидаемое изменение изображения. Авторская копия, слой и pack
разделены. При недоступности полного Portal Lab route в authoring
режиме используем короткую предусмотренную live route с
соответствующим oracle, явно фиксируем достигнутую границу.
Старый endpoint harness теряет product cache при копировании
published snapshot, поэтому сам по себе не доказывает incremental cook.

Первый staged pack `41f61aa8` скопирован за 757 мс.
Исходный авторский pack на 200 000 размещений остался неизменённым. Первый
viewer запущен через 124,108 мс после copy, без payload read
со стороны harness. Второй через 66,066 мс после buffered
read/hash 194 745 559 B (262,648 мс). Оба code 0, оба post-hash
прошли. Верхние границы process-to-full PNG 4,636 и 4,467 с,
интервалы пересекаются. Тот же полный PNG и первые две
движущиеся позы. Coarse PNG различался. Оба состояния OS/driver
cache неизвестны. Данные в `artifacts/staged-pack-startup/pair-1`.

Six-lap viewer PID 26280 и PTY 92748 закрылись с code 0.
Независимая редукция насчитала 315,122 с движения по принятым
соседним позам с проверкой скорости, 0 coverage holds и все
14 PNG. Таймер приложения p95/p99 17,471/18,145 мс в движении.
Логические резервы и выборки WDDM стабильны в кругах 4–6.
Медиана working set в тех же кругах выросла на 2,402 МиБ,
причина пока открыта. Проверены release и повторная загрузка
обоих terrain срезов, завершающее освобождение stale textures.
Вход и отчёт `artifacts/staged-pack-startup/soak-1`.

Тот же `41f61aa8` подтвердил editor V7 на Portal Lab. Реальный
panel выполнил move/Undo/Redo стойки. Скульптура при отдельном
выборе и Save перенесена на 0,5 м. Новый editor PID 20548
и обычный packed viewer показали сохранённые base, pose и marker.
Кисти высоты, сглаживания и материала прошли общую границу.
1 734 height/material checks, 13 точек шва, две изменённые
страницы и семь точных рёбер. Reopen и cook совпали в заданной
области 310×190, где исходный вид отличается на 10 225 пикселей.
Инкрементальный cook перестроил 1 сцену и 4 страницы, переиспользовал
1 сцену и 8 страниц, записал 35 199 B. Повтор без изменения
записал 0 B. Исходные SHA сохранены. Нативный слот закрыт
в 20:34:06.528Z. [Отчёт](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md)

Desktop Duplication control 01 с собственным окном GDI подтвердил
положение на DISPLAY1 и отфильтровал 144 события потери foreground.
277 AcquireNextFrame завершились timeout, ни одного desktop image.
GDI fixture не даёт независимый compositor present ID. Сохраняем
исходный отрицательный контроль. Следующая гипотеза проверяется
маленьким D3D11 flip swapchain с receipt успешного Present и
DXGI stats. Viewer с capture пока не запущен.


D3D11 контроль 02 на DISPLAY1 подтвердил 111 последовательных
успешных submitted Present IDs. После первого DISJOINT все
110 успешных GetFrameStatistics содержали нулевые показания.
Observer снова записал 277 timeout и 144 отклонения из-за
foreground. Оба PID завершились с кодом 0, capture к viewer
не подключали. Эти API на стенде не дали показаний, пригодных
для сравнения кадров. [Контроли показа](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md)


## Причина роста памяти между кругами

Предыдущий turn дал продвижение. `211d900` записал exact
`41f61aa8` startup, шесть кругов и editor round trip. Логические
резервы и WDDM-выборки повторились, медиана working set выросла с
690,832 до 693,234 МиБ на последних трёх кругах. Источник роста
надо измерить. Это ещё не доказательство утечки.

Переиспользуем Bevy 0.20.1 `trace_tracy_memory` и Tracy 0.14.1.
Диагностический release собирается из чистых исходников
`41f61aa8` с отдельными неизменяемыми артефактами. Обычная сборка
и входные файлы прежние. Сначала проверяем offline exporter на
известных allocation/free и валидный collector attach. Целевой
прогон использует 200k и тот же JSON, ракурс, скорости и budgets.
Memory trace должен покрыть не менее трёх полных кругов, с bounded
временем, лимитом памяти collector и watchdog на owned processes.
При пропуске allocation events, незавершённом захвате или позднем
подключении явно ограничиваем вывод. Кадры профилированной
сборки не участвуют в пороге обычного runtime.

Exporter сохраняет на границах одинаковой фазы allocation count,
live requested bytes, alloc/free churn, retained cohorts и stacks.
Каждый lifetime учитывается по отдельной записи, включая повторное
использование адреса. Границы привязаны к маркерам фактических lap.
Объёмы Rust requested allocations сравниваем по фазам с private
bytes и рабочим набором ОС. Страницы аллокатора, стеки, кэш драйвера
и нативные выделения остаются за областью Rust счётчика. Если нужно
принять исправление, отдельно требуется контролируемый обычный A/B.

Самопроверка: synthetic контроль должен показать видимый retained
lifetime, освобождение и повторное использование адреса. Снимки
совпадающих поз, реальная траектория и bounded budgets подтверждают
репрезентативность маршрута. Заимствованное правило ownership
из локального *Streaming the world of Horizon Zero Dawn*, стр.
15–19, 23–27, позволяет различить живых владельцев и сырой объём
процесса. Числа PS4 не используются. Аллокатор production не
меняем до измерения.


Повторная независимая редукция исходного обычного soak сопоставила
память с позой. На восточном участке X240–600 медианы между
кругами 4 и 6 выросли на 2,367 MiB working set и 2,780 MiB private.
На западном участке рост меньший, с падением на круге 5. WDDM
и viewer reservations повторились. Из 12 midpoint readback
одна выборка около callback показала +14,2 MiB private и WS,
следующая через ~1 с вернулась к базовому уровню. Окна 2,5–6 с
после readback не подтверждают необратимую ступень на каждом
кадре. Это выборки около 1 Гц с неопределённостью QPC 261,5 мс.
Они не исключают более короткие всплески.

Для экспортера получены официальные Tracy v0.14.1, commit
`30997d5ca6bb632cc10807a1da8a6d3de0aeeb3c`, archive SHA-256
`E9D527343623435DE954A72AD211A1AE4B205CB877D5CC81B8BD505AAC0A2CDE`
и закреплённые серверные зависимости. Диагностическая сборка
из `41f61aa8` запущена отдельно. Трасса on-demand включает
только наблюдаемые события после attach. Обязателен настоящий
финальный marker и полный сохранённый файл при любом коде выхода
collector. Публичный release tracer и ссылки сохраняем в отчёте.


Cargo diagnostic release завершился с кодом 0 за 4m30s.
Viewer SHA-256
`817841E9D5295469AAA948EB9A8340BD88967BA289E327C348D4D72719636CB8`.
PDB GUID `94F189E3-F70E-417E-9542-225EB0C120C5`, age 1
совпадают с PE, PDB сохранён. Полная сборочная квитанция
в `artifacts/route-heap/build-41f61aa-memory`.

Exporter проверен настоящим трассировочным контролем. Первый
fixture отказался при несовпавшем адресе двух запросов в MSVC
monotonic arena. Второй последовательно создал две lifetimes в
одном заранее выделенном буфере. По четырём границам получены
32→96→128→96 B, три освобождения, одна запись открыта на момент
отключения, 56 стековых фреймов и распознанные claim/release.
Сохранены оба захвата и независимый verifier. Все процессы контроля
закрылись.

Native `heap-01` запущен отдельным диагностическим viewer PID
33084, collector PID 1504 и PTY 65628. Точный локальный TCP tuple
подтверждён между этими PID. В тесте прежний 3440×1440 preset,
те же ресурсы 200k и камеры. Стартовый target readback в этой
сборке 9,799 с. Приёмочный startup из обычной сборки рассматривается
отдельно. Tracer ограничен 8% внутреннего memory usage, поэтому
наличие файла или exit 0 не подтверждают последний lap.


### Полный контроль без накопления стеков

`heap-01` закрыл collector раньше viewer. Трасса 405 092 891 B
осталась для ранних stacks. Финальный viewer завершится под тем же
watchdog; анализируем реальные markers после закрытия. Для поздних
кругов не переносим вывод из trace с неизвестным пределом события.

Подготовить в отдельном чистом worktree диагностическую сборку
с Cargo feature `allocator-metrics`. Обычный `System` остаётся
allocator. Добавляется один atomic requested-live-bytes counter
с начала процесса, без адресов, стеков, выделений и больших буферов
в hot path. `alloc` и `alloc_zeroed` учитываются только при
успехе, `dealloc` вычитает предоставленный valid Layout,
`realloc` меняет только дельту после успеха. Timestamp и срез
снимаются на тех же route event/leg/pose. Можно добавить
диагностическую колонку в flight CSV только под этой feature
для однозначной выборки совпадающих координат. Обычные артефакты
и формат сохраняются. Прямую Bevy memory feature одновременно не включать.

Самопроверка: независимый локальный instance allocator должен
показать успешные alloc/zeroed/grow/shrink/free. Для отказа realloc
проверить, что ветка обновления проходит только при ненулевом
результате. Сохранить те же аргументы вызовов System. Обычный release
и Rust scope отделены; сравниваем динамику внутри каждого запуска.
Принимаем только шесть завершённых кругов, проверяем те же PNG, budgets,
startup coverage и OS memory samples. Зарегистрированные байты
не включают резерв арены, деcommitted pages, нативные handles или
память драйвера. До результата диагностическую ветку в продукт
не интегрируем.


### Постоянная CPU-копия portal render target

Частичная трасса `heap-01` дала конкретный крупный стек 19 814 400 B
`render::setup → Image::new_target_texture` на 3440×1440. Он
повторился на обеих наблюдаемых границах. Это фиксированная
аллокация, а не найденная причина позднего роста.

Текущий Bevy 0.20.1 конструктор создаёт Vec нулей BGRA8 и
сохраняет его в `Image::data`. Aperture только сэмплирует GPU
attachment после подтверждённого render view. Resize добавляет
новый asset и не требует CPU pixels или копирования старого
изображения. Использовать `Image::new_uninit` с теми же размером,
форматом и usage flags для прямого GPU texture creation. Оставить
те же camera setup, clear, sampler, readiness и asset lifetime.
Замену размера продолжают делать через новый handle. Флаги
`copy_on_resize` нового API не включать.

Самопроверка: unit проверяет descriptor и отсутствие data для
конкретного render target. Обычный release Portal Lab normal/limited
должен дать те же 44 PNG и lifecycle на обоих проходах. Случай
resize требует проверки actual path, если существующий harness
даёт его воспроизвести. Отдельный 3440 exterior и сравнение
Rust output у того же первого этапа дают measured footprint.
Применение патча ждёт этих результатов. Не связывать этот эффект
с late lap growth.


`heap-01` зрительно прошёл шесть кругов, но память Tracy
заканчивается в 117,081 с до конца leg 4. 33 554 563 lifetimes,
из них 32 779 413 имеют наблюдаемый free. Первый круг
254 306 855 → 233 238 332 B. Сохранены resolved stacks и
частичный scope. Крупный неизменный BGRA target 19 814 400 B
подтверждён на двух границах. [Отчёт](ROUTE_HEAP_EVIDENCE.md)

`36e1afd2` изолирован в work/allocator-metrics. Сборка, тест
System wrapper и строгий Clippy прошли. PID 29368 и PTY 61238
завершили 333,619 с, закрылись кодом 0 и сохранили тот же pack.
На точном западном endpoint 233 224 977 B в круге 1 и 234 793 169 B
в круге 6. Круг 5 был выше круга 6 на 178 408 B. На поздних
кругах 4→6 в одинаковых окнах X240–600 медианы Rust выросли
на 0,717/0,989 МиБ east/west и private commit на 2,008/2,191 МиБ.
WDDM медианы совпали. В analysis используем консервативный QPC
join 649,8 мс, независимый verifier и хеш его вывода.
Владелец прироста аллокаций остаётся неизвестным. Счётчик в
основной бинарник не интегрирован.

`e58809a1` приготовлен в отдельном worktree. Изменение только
создания portal target с тем же descriptor и отсутствующими
host pixels. Exact focused test, fmt, strict viewer Clippy и
обычный release прошли. Измерения на native viewer назначены
после прохождения всех ворот.


Обычный `e58809a1` прошёл strict Portal Lab, 44/44 PNG и lifecycle,
а также отдельный 3440 horizon lap. Полный стартовый target process
upper 4,601 с, 0 coverage holds, 4/4 PNG совпали с `41f61aa8`.
В нативной сессии наблюдённый пик WS 666,008 МиБ, private 1185,473 МиБ.
Отдельный интерактивный resize и парный замер процесса открыты.
Патч принят по измеренному прежнему allocation 19 814 400 B, отсутствию
data у нового constructor и exact GPU parity. No-data путь применим
и к fresh handle при смене размера. RAM growth диагностику сохраняем
как отдельный открытый вопрос. [Замеры и проверки](ROUTE_HEAP_EVIDENCE.md)


## Поздний профиль владельцев памяти

Предыдущий turn дал продвижение. `4ac3764` сохранил шестикруговой
Rust-counter и partial Tracy, `e58809a` убрал подтверждённые
19 814 400 B из портальной CPU-копии с GPU parity. Не смешиваем
экономию постоянного буфера и небольшой поздний рост.

Взять уже frozen Tracy `41f61aa8`, где есть исходный рост и
совпадающий PDB, и тот же 3440 horizon preset, staged pack,
6 кругов. Collector подключается только после реального midpoint
readback leg 6, с целевой регистрацией loopback tuple до leg 7.
Тёплые круги 1–3 прогоняются в этом же процессе. В RUST_LOG
оставить warning/error и INFO flight markers, чтобы сократить
зоны. Лимит collector рассчитывается до запуска. Сохранить
суммарный guard 8 GiB private для owned processes и ограничение
файла, прежний watchdog и post-hash. Цель не менее двух полностью
наблюдаемых поздних кругов, желательно все три.

Использовать каждую наблюдаемую lifetime один раз. На концах
одинаковых кругов сравнить cohorts, рожденные после attach,
alloc/free balance и живые запросы по именованным стекам.
Записи на общих адресах различаются по времени. Аллокации до
attach и их frees остаются неизвестными, поэтому поздний
профиль не воспроизводит полный process-wide Rust live total.
Абсолютные числа сопоставляем только внутри соответствующей
трассы. Искомое доказательство владельца — повторный рост
нескольких независимых cohorts в одном месте кода, проверка
реальных strong references и освобождения, а затем причинный A/B.
При отсутствии такой связи сохраняем исходные границы без
утверждения об утечке.

Самопроверка: корневые сцена и preset только читаются, start-tail
подтверждён route+PID+trace marker, не по размеру файла или exit
code. Target/trajectory/readbacks/budgets проверяются отдельно.
Known allocator controls с reuse и preattachment scope покрывают
критические ошибки редукции. Локальный доклад *Streaming the world
of Horizon Zero Dawn*, стр. 21–27, связывает освобождение с реальными
владельцами; его значения и формат не заимствуются.


`late-01` штатно закрыл viewer, collector и offline decoder.
Обязательные 14 readback и coverage прошли. Декодированы W6,
W8, W10, после чего трасса закончилась на шестом круге.
7 166 158 → 9 496 073 → 10 489 072 B относятся к видимым
post-attach lifetimes. Из новых аллокаций первого интервала
1 721 936 B пережили следующий возврат. Стек 13707 удержал один
Rust HashMap на 1 327 120 B в Vulkan FreeListAllocator. Цепочка
доходит до static-instance buffer creation. Во втором интервале
сумма этого стека не изменилась. Возможную повторную ступень
tracker/bind-group отделяем от allocator metadata и alias символов.

Для проверки повторяемости текущие точные exe, pack, preset,
filter и guards повторяем с подключением на midpoint leg 8.
Новый отсчёт даст W8, W10, W12 и соседний шестой круг. Два
сеанса наблюдают один и тот же интервал W8→W10 отдельно.
Сравниваем источники по полным нормализованным стекам, а числа
наблюдаемой opening памяти интерпретируем с отдельным временем
подключения. Для позднего родившегося cohort требуем проверенный
следующий возврат в той же трассе. Это закрывает реальный пробел
гранулярности первого захвата, который доходил только до leg 11.
Native slot остаётся последовательным, конфиг качества и данные
те же, SHA после обоих.


Совпадающая цепочка submit/barriers в late-01 может относиться
к `wgpu_hal::vulkan::CommandEncoder.temp.buffer_barriers`.
Исходник держит каждый Vec внутри переиспользуемого encoder.
Размер элемента Win64 `vk::BufferMemoryBarrier` 56 B. Все
агрегаты стека 8711 кратны 56×32, но это косвенный признак.
В `wgpu_core` также есть временные Vec и долгоживущие trackers.

Проверяем ограниченную гистограмму размеров каждой наблюдаемой
lifetime для тех же reported stacks. Гистограмма должна
сходиться с точным alloc/free/opening/closing и survivor итогом
по каждому ключу. Если объёмы подходят, проверяем return
address по exact PE/PDB, чтобы отличить временный Vec от
encoder scratch. Оптимизацию не связываем с общей RAM без
контролируемой проверки. Исходный late exporter и сырые
артефакты остаются доступными.


`late-02` подключился после leg 8 midpoint (211,754 с)
и сохранил W8, W10, W12. Все нативные процессы закрылись,
12 плеч и 14 readbacks прошли. Прежний pack hash и 30 shared
параметров совпали. Обе серии post-attach сравнимы по пути,
но содержат разные ранее учтённые lifetimes. Raw и strict
evidence в `artifacts/route-heap/late/late-02`.

Перекрытие W8→W10 подтвердило один и тот же стек
`wgpu::Queue::submit` с net +98 560/+100 352 B. В следующем
интервале +53 760 B. Из родившихся в lap5 96 768 B этого стека
живы на W12. Сверка размеров для обоих trace и disassembly
PE с точным runtime image base подтвердили
`CommandEncoder.temp.buffer_barriers`. Рост Vec 56 B на
элемент и запись Vulkan sType 0x2c установлены по коду,
без опоры только на PDB alias. При reset очищается length,
а reuse пула держит capacity. Точный владелец установлен
для этой части live bytes. Общий RAM plateau, остальные
источники роста и актуальная эффективность оптимизации
остаются открытыми. Прямых изменений runtime в этом turn нет.
[Отчёт позднего профиля](ROUTE_HEAP_EVIDENCE.md)


## Bind groups без зарегистрированных skins

Предыдущий turn дал продвижение. `968a0cf` установил
`Vulkan CommandEncoder.temp.buffer_barriers` для повторившихся
~100 KB. Этот scratch в текущем профиле даёт только часть роста.
Отдельно late-01 подтвердил повторяемую ненужную работу:
на 200k без skin два пути `MeshLayouts::skinned/skinned_motion`
создали 16 470 и 16 326 аллокаций, 5 006 880 и 4 963 104 B
суммарного трафика за соседние круги. Первый cohort целиком
вышел к следующему срезу. Уменьшение этого трафика не считаем
объяснением plateau.

В локальном Bevy 0.20.1 добавляем один marker Resource
`SkipUnusedSkinnedMeshBindGroups`. Default PbrPlugin его не
устанавливает. Mundus вставляет marker в RenderApp. Каждый кадр
`prepare_mesh_bind_groups` один раз проверяет ту же карту,
из которой `SetMeshBindGroup` получает skin offset. Если
marker задан и карта пуста, пропускается только пара обычных
skinned bind groups. При хотя бы одном skin доступны сразу обе
motion-версии для всех фаз. Shader layout, custom getter без marker,
morph, lightmaps, static instances и подготовка skin buffers
сохраняют прежний контракт. Долгоживущая кэшизация bind groups
требовала бы версии всех model/skin buffer bindings и здесь лишняя.

Самопроверка: локальный процедурный skin fixture с реальными GPU
draws и MotionVectorPrepass подтверждает штатную библиотеку при
пустой карте, opt-in при пустой карте, первый skin, удаление
последнего и reappearance. Проверяем реально подготовленные
группы и пиксели. Положительную геометрию строим по pinned Bevy
`examples/animation/custom_skinned_mesh.rs` без внешних моделей.
Штатный Portal Lab 44 PNG и 200k horizon 3440×1440 должны
совпасть по обязательным pixels и readiness. Измеряем обычные
pre/post release в обоих порядках, без Tracy. Для отчёта об эффекте
отдельно различаем выполнение ветки и шум общего wall interval.
Решение обратимо, исходный pack и authoring не меняются.


Готов точный `22399dd`. Обычный и Tracy strict Clippy, fmt,
187 workspace тестов, locked release прошли. Независимое
ревью подтвердило тот же skin map, расписание extraction/prepare,
оба preprocessing пути и консервативный default PbrPlugin.
При включении marker в viewer GPU/CPU fixture подтвердили
4→0 и 2→0 подготовленных групп при пустой карте. При наличии
skin обе motion-версии доступны. Все 28 RGB пар совпали,
включая реальную деформацию, удаление последнего и reattach.
Четырёхкадровое окно проверяет установившееся состояние.
Граница первого кадра опирается на расписание в исходнике.

Portal Lab прошёл 44/44. Обе 200k пары при 3440/120 Hz
закрылись с exact PNG, startup, texture/terrain/mesh lifecycle.
Wall p95 Δ −0,006/+0,017 мс, устойчивый выигрыш по кадру,
старту или sampled RAM не обнаружен. В overhead-reducer
сохранён первый schema KeyError, уточнённая adaptation
проверила отсутствие collector по independent raw. Native
повтор не требовался. 44/16 checkpoints и raw evidence закрыты.
[Отчёт](SKINNED_BIND_GROUP_EVIDENCE.md)

Локальный *The Visibility Buffer*, стр. 2–5, подтверждает
полезность раздельного измерения видимости и shading.
Измерение текущего узкого участка использует фактический
Bevy pipeline, меняется работа подготовки bind groups,
алгоритм visibility buffer здесь не переносится.


### 2026-11-20. Проверка режима предъявления на маршруте у горизонта

План до запуска. Берём один замороженный обычный release
`22399dd88db184bec87ad213745b93e503cd78aa`, SHA-256 `D178D028…AD80C7`,
пакет 200k из staged-pack-startup/pair-1, 3440×1440 при 120 Гц,
Vulkan, наклон 0°, скорость 60/75 м/с. Основной конфиг
без поля `window.present_mode` запрашивает FIFO. Вторая
конфигурация добавляет только `auto_no_vsync`. Bevy 0.20.1
просматривает Immediate, Mailbox, FIFO по порядку. Один
узкий DEBUG-фильтр в обоих случаях запишет конкретный режим
в конфигурации поверхности wgpu. До запуска проверяем
синтетическую отказную пробу неверного хеша или режима.
Одинаковное чтение пакета перед каждым прогоном и порядок AB/BA.

Самопроверка плана. Сравнение определено только при одинаковых
pin бинарника и пакета, действительном FIFO и отличном режиме
в контрольной переменной, подтверждённом разрешении, реальном
движении, одинаковых обязательных PNG и завершённом texture,
terrain и mesh lifecycle. Фиксируем startup до target и
readback, интервал кадров приложения p50/p95/p99, оба
направления и разворот, foreground, wall/streaming и sampled
memory. Любой fallback в FIFO не даёт ответа о разнице
режимов. Вывод о снижении интервала принимаем при одинаковом
направлении обеих пар. Проверяем DEBUG во время движения.
Физическое предъявление остаётся отдельной приёмкой. Критерии
ACCEPTANCE и штатный FIFO сохраняются. Исходный фреймворк и
целевой исполняемый файл остаются одной ревизии для обеих рук.

Опция глубины очереди имеет прямую точку подключения в Bevy
`Window.desired_maximum_frame_latency`. Изменение имеет смысл
после проверки present mode. Значение относится к запрошенной
глубине, wgpu ограничивает его данными поверхности, Vulkan
запрашивает минимум изображений на единицу больше. У пользователя
есть разрешение на форки, если пригодное исправление требует
изменить библиотеку.



План следующего дифференциального замера подготовлен после первого
прогона с реальным Immediate. Текущий `wgpu-hal 30.0.2` создаёт
Windows acquire fence независимо от режима. [Upstream #10714](https://github.com/gfx-rs/wgpu/pull/10714)
ограничивает только создание fence режимами FIFO и FIFO Relaxed.
Для проверки готовим вне отслеживаемого дерева две локальные
копии закреплённого архива. В обеих одинаковые Tracy spans вокруг
post-acquire wait и reset. В одной также условие upstream.
Сохраняем исходный checksum, файлы патча и locked offline
resolution. Готовим исходники без компиляции параллельно
обычному A/B.

Самопроверка. Контроль сохраняет отдельное ожидание prior submission
для reuse acquire semaphore, binary semaphore первого image submit,
сигнал render-complete на present, timeout/error, unconfigure,
порядок и владение ресурсами. Сигналов на один frame меньше только
у диагностического host fence, для Immediate/Mailbox, как в upstream.
Компиляция и нативный запуск после завершения основной матрицы.
Сначала проверяем на точных FIFO и Immediate, есть ли материальное
ожидание в обоих путях. Сравнение бэкпорта при том же Immediate
и FIFO-контроль полезны при ненулевом ожидании. Require actual
mode, frame join, route/transition/world readiness, exact checkpoints,
clean exit. Перед возможным включением в движок нужны ordinary
замеры, resize/surface reconfigure и контроль FIFO.



Первый AB/BA `artifacts/present-mode-route/matrix-01` закрыт
с четырьмя точными режимами Vulkan при 3440×1440 и прежним
requested latency 2. Независимая проверка `process.csv`
обнаружила, что обратный Immediate был foreground лишь на
9 из 50 sampled строк процесса. Первый FIFO и Immediate
дали 59/60 и 60/61, обратный FIFO 57/61. Заранее проверенный
артефакт сравнения сохраняет потерю фокуса. Отбраковываем
обратную пару для inference о режиме и повторяем её целиком
с теми же пинами. До вычисления эффекта ужесточаем gate
до устойчивого foreground в окнах движения.

В повторной обратной паре потеря foreground продолжилась.
В обоих обратных порядках нет общей подходящей области X240–600
даже отдельно по направлениям. Gate выполнен только первой
парой. В подтверждённом движении p50/p95/p99 FIFO составили
8,518/12,916/14,112 мс, Immediate 5,150/12,687/13,870 мс.
Восточный X240–600 почти не выиграл, на западном p95
8,817→5,137 мс. Окна старта перекрылись. Единичное наблюдение
пиков working set/private и WDDM собрано с 54/55 точек движения.
Все шесть запусков прошли проверки траектории, покрытий,
точных 96 mips, 97 подтверждённых terrain owners и 2 mesh LOD. Четыре PNG
по одному checkpoint в каждой позе совпали во всех запусках.
Штатный FIFO сохранён. Физический показ не измерен.
[Отчёт](VULKAN_PRESENT_MODE_EVIDENCE.md)

Переиспользуем прежние Tracy join и launch closure механизмы
на текущих пакетах, добавив прямое подтверждение режима и foreground
по всему анализируемому окну. В контрольном HAL оба режима,
а в бэкпорте FIFO требуют post-acquire wait/reset на том же потоке
после raw acquire. Immediate с бэкпортом требует полный join
parent, prior submission, raw acquire и present с отсутствием
post-fence spans по условию исходника. Для устранения потери
foreground начальный диагностический участок может быть короче
полного круга. Обнаружение потери фокуса остаётся причиной
исключить соответствующий участок из приёмочного PERF.

Контрольный Tracy release из точного чистого `22399dd` собран
locked/offline Rust 1.99.1 с локальным override. Cargo подтвердил
420 одинаковых узлов и 1755 рёбер графа. Выпущенный PE содержит
абсолютный путь контрольного `native.rs` и оба wait/reset spans.
SHA-256 бинарника
`8FDF2C31B37171880D3DF0F6403646A86A7D6243BEAD683DE5F5D3EF838A0090`.
Чек `hal-prep/build-control/receipt.json` имеет SHA-256
`91B0A23820F76F1465248673E61DC2230A612A08CD99740161D1845B7238B9C7`.
Tracy запуск и сборка варианта с бэкпортом впереди.

### 2026-11-20. Парные Tracy замеры Windows acquire fence

От `b486f10` продолжаем диагностику на точном чистом
`22399dd`. Единственный контрольный Tracy бинарник с SHA
`8FDF2C31…A0090`, пак 200k, Vulkan, 3440×1440/120 Гц,
pitch 0°, один круг 60/75 м/с. Единственная разница двух
конфигов — `window.present_mode`. Проверяем реально выбранные
FIFO и Immediate, лог программы и идентичность входных данных.
Сборка и нативные измерения взаимно исключаются.

Самопроверка до запуска. Берём заранее заданный восточный
участок X240–600, полное покрытие проверенными выборками
foreground без наблюдаемой потери фокуса и без разрыва выборок
дольше 2 с. Западный участок тех же координат служит вторым
окном, если он проходит одинаковый gate. На каждой принятой
строке проверяется уникальная привязка ordinal Update/Render
и порядок на одном потоке: parent → prior submission → raw
acquire → post-acquire wait/reset. Present отдельно. Для
каждого окна требуем ≥95% полных join и ≥100 строк. При
подготовке верификатора проверяем неверный режим, потерю
фокуса и пропущенные fence spans. Обязательные цели старта,
terrain, textures, mesh и точные PNG сверяются отдельно.
Неудачное окно сохраняется, вывод остаётся ограничен прошедшими
окнами. Это замер CPU wall интервалов под Tracy.

Если успешный Immediate capture показывает post-acquire
p95 ≥1 мс, сравниваем точный upstream-бэкпорт при том же
режиме и собираем FIFO-контроль. Проверяем отсутствие только
обоих post-fence spans при доказанном полном пути acquire/present.
В FIFO оба исходных замера wait/reset должны сохраниться.
Принятие изменения для обычного viewer требует отдельной
неинструментированной проверки. Физический показ требует
самостоятельного измерения.

Контрольный FIFO закрыл viewer и локальный Tracy с кодами 0.
Tracy собрал 5902 frame marks, сохранил файл 48,06 MB.
Сырые process samples после первой выборки подтверждают
foreground (104/105), все три обязательных PNG независимо
совпали с ordinary эталоном. Первая автоматическая проверка
конкретного режима остановилась на дополнительном Tracy
span prefix в DEBUG. Raw запись однозначно содержит Fifo,
extent 3440×1440 и запрошенную глубину 2. Адаптация проверяет
сохранённый лог и продолжает только Immediate.

Контрольный Immediate прошёл предпроверку режима после
исправления совместимости логов. Оба viewer и collector
закрылись с кодами 0. Две траектории и их точные восемь PNG,
96 mips, 97 terrain owners и 2 mesh LOD прошли native gate.
Восточный FIFO исключён из строгого сопоставления. Задержка
синхронной выборки процесса оставила пробел 10,842 с.
Пригодный западный участок дал p95 fence 4,8611 мс (FIFO)
и 0,0012 мс (Immediate). Direct Immediate east p95 0,0015 мс,
весь post-acquire tail 0,01004 мс. Порог 1 мс не достигнут.
Сборка и запуск кандидата сняты с плана для этой гипотезы.

В той же трассе Immediate восточный Render p95 15,7278 мс,
prepare_windows 0,0347 мс. Следующий шаг без нативного запуска —
селективный экспорт уже записанных `main_render_schedule`,
`RenderGraph`, `finish_command_buffers`, `present_frames` и
доступных submit children. Используем тот же clock/ordinal
и те же проверенные окна. Пригодность требует ≥95% привязок,
уникальных родительских интервалов и доказанного вложения.
Суммируем только непересекающиеся интервалы по каждой строке.
Дочерние интервалы на других потоках выводим отдельно, их
длительности не вычитаем из wall времени render-потока.
Непокрытые стадии остаются остатком, а CPU wall отчёт
сопоставляем с прежним диапазоном GPU timestamps отдельно.


Строгий render breakdown подтвердил Восток Immediate 452/452.
P95 Render 15,728 мс, batch finish 11,390 мс, самый длинный
worker finish 10,817 мс, один Bevy graph submit 0,495 мс
на пачки из 12–13 буферов. У самого длинного worker был label
main opaque в 356/452 кадров, per-view shadow в 96/452.
West submit p95 0,294/0,363 мс Immediate/FIFO.
ECS `ApplyDeferred` используется для эксклюзивных изменений
World. GPU command buffers имеют отдельный ordered batch
и блокирующий join параллельного finish. Сценарий перехода
от worker к HAL внутри одного длинного энкодера ещё открыт.
[Трассы и исходники](VULKAN_PRESENT_MODE_EVIDENCE.md)

Транскрипт Unreal Fest добавлен с SHA и диапазонами
в [индекс](../../references/INDEX.md). Его применение —
проверять перекрытие работ и зависимости по номеру кадра.
Следующий узкий запуск может включить готовый
`wgpu_core::command` INFO на том же бинарнике, с отдельно
сэмплируемым foreground. Сравнить время до старта worker,
`CommandEncoder::finish`, дочерние barrier/pass spans и
окончание worker. Все результаты отдельно от ordinary run.
Portal-before-main, порядок буферов, exact readback и бюджеты
остаются обязательными при возможной оптимизации.

### 2026-11-20. Офлайн-анализ кадра и материалов

Goal остаётся paused. Разрешён разбор сохранённых трасс,
материалов и малые CPU-only проверки. Viewer, live sampler,
графические тесты, бенчмарки и сборки движка не запускаем.

План и самопроверка. На прежних строгих ordinal и focus
окнах повторно связываем каждый writer-owned encoder span
с единственным `finish_command_buffers`. На кадр фиксируем
время от входа в батч до старта первого и последнего
завершившегося encoder, его длительность, время от конца
последнего encoder до выхода и число участников, включая
render thread. Разложение по последней задаче должно точно
покрывать родительский интервал. Проверяем дубликат и выход
за границы, источники, хеши и 452/452 east rows.
Сопоставляем с западом по размерам batch, без переноса
результата на физическое GPU-время и с сохранением исходного
отклонения FIFO east. Используем офлайн CSV и Tracy export.

Далее смотрим переносимые механики доклада и остальных
локальных материалов. Кандидат на небольшое офлайн
улучшение измерений — вынести получение foreground QPC из
петли WDDM/CIM. Контракт сохраняет exclusive owned PID,
монотонные точки, текущий gate 2 с, отсутствие синтетических
samples, прозрачность missed slots и завершение под владельцем.
Нативная проверка будущего sampler остаётся после паузы.


Офлайн critical path доказал: главный opaque encoder был
самой долгой и последней задачей во всех 452 кадрах востока
Immediate. Из них 96 на Render, 356 на рабочем потоке.
P95 от входа в батч до старта 0,0627 мс, задача 11,3151 мс,
хвост join 0,0154 мс. Длительность включает возможные
ожидания внутри задачи. Тайминг позднего dispatch и сортировки
в готовом батче объясняет лишь малую часть наблюдаемого хвоста.
Точный повтор отчёта и отрицательные проверки прошли.

Офлайн terrain replay разделил 97 видимых и 123 удерживаемых
стартовых буфера. Оценка U16 — 98 208 и 110 688 B логической
экономии соответственно, или 2 466 144 B по всем upload
events маршрута. Повтор побайтно совпал. Изменение формата
viewer оставлено до отдельной проверки. Сохранены вычисления
и ограничения Bevy slabs.

Прототип независимого foreground sampler прошёл fake-only
тесты границ QPC, потерянных слотов, неизвестного/чужого PID
и ограниченного join. Старый пробел 10,842 с по-прежнему
отклоняется. Нативное подключение и проверка после паузы.
Главный следующий замер отделяет этапы трансляции opaque
внутри wgpu от ожиданий. Дальние proxy, тени, portal RTT,
склейка grass patches и camera-cut depth history
привязаны к явным проверкам и текущей реализации.
[Разбор материалов и результаты](OFFLINE_OPTIMIZATION_REVIEW.md)

### 2026-11-20. Общая идентичность кадра и CPU проверки окружения

Goal остаётся paused. Запуск окон, viewer и GPU-замеры не
входят в текущую работу. Пользователь разрешил реализацию
и CPU проверки. Тестовую компиляцию запускаем по одному
пакету/задаче и только без нативного рендера.

Frame timeline. Переиспользуем opt-in terrain flight
`profiling.gpu_frame_timing` и его `flight_row` (1-based) как
единственный ID между Game, Extract, RenderGraph submit и GPU.
Отдельная CSV хранит CPU точки одного монотонного источника,
включая Game begin/end, extract и доступные границы рендера.
Рядом остаётся GPU duration в собственной шкале и явный статус
timestamp. Не вычитаем часы CPU из ticks GPU. Пропущенный render,
повторный extraction, неподдерживаемые query и очередь записи
должны быть видны. Старые flight.csv и gpu_frame_timing.csv
сохраняют контракт. Горячий поток не блокируется на writer.
CPU тесты проверяют точные ID и отсутствие склейки соседних
кадров при повторе/пропуске, не требуют Device или Window.
На продакшн ветку принимается только проверенная схема.

Wormhole. Из exterior через видимый проём просматривается и
посещается отдельное пространство. Его форма и координаты
не вычисляются из модели фасада. Через двунаправленную связь
переносится поза, сохраняется вид, допускается prefetch до
пересечения. Семантика одинакова для текущей пары пространств
и будущих authored links.

CPU proof окружения. Проекция размера проёма из обычной камеры
с clipping на near/four sides и проверкой неоднозначного случая;
перепроверка по сохранённым позам Portal Lab. Для травы сравнить
исходные bounds и OR плоскостных тестов с union AABB. Слияние
разных bounds может повысить число shadow draws, конкретный
пример должен уметь это показать. Для каскадов проверяем текущие
настройки и наличие per-cascade наблюдений в исходниках/архиве.
Геометрические результаты не заменяют GPU визуальную приёмку.
Depth history остаётся частью эксперимента с occlusion culling.

Для использования CSV добавим небольшой офлайн reader к
существующим route tools. Проверяем уникальные `flight_row`
и источник `flight.csv`, согласованность accepted IDs,
неубывающие CPU marks, явные пропуски/неподдерживаемый GPU.
Результат — p95 CPU стадий и их медленные row IDs, отдельно
GPU durations из ticks, без перевода в CPU clock. Для
проверки используем синтетические CSV, включая перепутанные
ID и сломанную монотонность, без записи новых трасс.

CPU инструментирование frame pipeline интегрировано в `750473f`
из `5ab267ffcf2ab2274076cfc540ff17ae069a06fc`.
На исходниках кандидата обычный locked offline Rust 1.99.1
`-j 1` выполнил 4 headless теста. Проверены default-off,
точное совпадение ID, mismatch/повтор/пропуск, GPU slot/queue
и обе очередности завершения Game/Render writer. Хеш чека
`DC7A8F66C173E2225052585D7F5D2C4CF433A4C43BE0747DC4A02BE6D3780CCB`,
лог в `artifacts/flight-frame-timeline`. Исходники в
основной ветке совпадают с проверенной рабочей копией.
Нативный viewer, Device и GPU-тесты не запускались.

Wormhole уточнён в §7.1 MUNDUS_GOAL. Replay RTT проверил
960×600 в двух режимах. Crop p50/p95 по 286 пригодным
позам = 63,33%/94,79% полной цели, вблизи требуется fallback
на всю цель. Слой рендера для crop пока не менялся.
Portal Lab даёт 0 merge grass пар с одинаковым материалом.
На 200k из 104 соседних пар равных AABB тоже 0. Контрпример
объединённого AABB добавил shadow draw. Архивный CPU
p95 записи каскадов Immediate 0,06401/0,26047 мс,
GPU timing по каскаду остаётся открытым.
[Проверки окружения](OFFLINE_OPTIMIZATION_REVIEW.md)


Офлайн reader `tools/verify_frame_timeline.py` принят в
`552a25b`. По одному каталогу прогона привязывает CPU и GPU
к исходным flight rows, проверяет статусы и счётчики, выводит
p50/p95/p99/max отдельно по шкалам и идентификаторы строк пика.
Самопроверка готовых/недоступных/пропущенных GPU samples и пяти
повреждённых сценариев прошла дважды. Исторический GPU sidecar
прошёл отдельную проверку 3341 результатов, из них 3340 с
валидной длительностью. Полная проверка новой совместной
записи ждёт нового прогона. Goal остаётся paused.

### 2026-11-20. Alpha-материалы, skinned нагрузка и возобновление замеров

Пользователь закрыл WoW и разрешил продолжить. Native измерения
допустимы. На момент проверки автоматический Goal API показывает
paused, доступные инструменты не меняют его на active.
Работа возобновляется в текущем диалоге. Полная приёмка прежняя.

Alpha. Дополнительное авторское поле BaseObject `alpha`
с explicit Opaque, Mask cutoff, Blend opacity, по умолчанию
Opaque для существующих V6 записей. Гарантии: конечный
нормализованный параметр, разные материалы в shared cache,
непрозрачный static batch не поглощает mask/blend. Оpaque
и mask используют существующие тени, blend не отбрасывает
непрозрачную тень. Cook/RGBA/VFS сохраняют texel alpha и тот же
pack/loose ключ. Нативные кадры на оригинальной геометрии
показывают дырки mask и видимый фон через blend. Проверяем
разницу глубины, реакцию на смену ракурса, cooker round trip и
старые opaque records. Не подменяем это новым полным миром.

Skinning. На локальном Unreal Fest (24:37–27:18) Nanite foliage
в демо использует ветки и костной ветер. Во Flax 1.13 общий
GPU bone buffer допускает один draw для одинаковых mesh/material.
Требуется своя оригинальная генерируемая нагрузка: один
mesh/material, отдельные skin offsets/позы, вспомогательные
пары поз, режимы 1, 512, 5 000, тени и измерение CPU/GPU.
Сначала использовать закреплённый Bevy. Раздельно доказать
реальную анимацию, число instances/draws и интервалы. Цифры
Flax не являются бюджетом Mundus. Вписывание skin asset
в authored mesh schema и оптимизация batching отдельны после
контрольных результатов. Код/ассеты из Skyrim или WoW не копируем.

Валидация. Счётчик CPU/GPU не подменяет физический показ.
Свежая обычная трасса 200k проверяет общий flight_row.
Один компилятор и один viewer владеют стендом последовательно.
Нативный артефакт принимается с фактами источника/бинарника/
конфига/пакета, полным lifecycle и точными проверками.

Пользователь явно перевёл Goal в active. Source audit подтвердил
локальный Flax `533d9332f34a98f1e858203cfca390ac94538c45`.
В Flax общий буфер и поэкземплярное смещение хранят текущие
и предыдущие кости. В Bevy уже есть общий storage-путь с двумя
буферами, current_skin_index и fallback без automatic batching.
Для benchmark сначала проверяем реальный draw раздел по фазам,
разные позы и число joint slots. Прежняя двухмешовая сцена
доказывает деформацию, но не масштаб instancing. При 5 000 rig
по четыре Mat4 ожидается 1 280 000 B полезных поз на буфер до
padding. Binding и объём подтверждаются устройством.

Для Alpha Lab штатный viewer получает узкий opt-in
`--capture-spawn PNG`. Обычные mounts, материалы, камера и
рендер используются без portal route. Снимок после готовности
spawn, геометрии и текстур и короткого устойчивого окна.
После GPU readback PNG записывается один раз без перезаписи
существующего файла, успех/ошибка и timeout завершают viewer.
Отдельный native oracle сверяет mask отверстие и непрозрачные
участки с контрольным фоном, две Blend панели и их перекрытие.
Из одного cook pack/loose должны дать эквивалентные пиксели.

На точном прежнем `975b580` один обычный 200k горизонтальный
круг с GPU timestamps закрылся exit 0. Валидны все 6040
сопоставлений, из них 5832 в движении, 0 writer drops.
Прежние четыре PNG совпали, 96 mips/97 terrain owners/2 LOD.
На общем CPU clock Game AfterLast → Extract p95 11,8516 мс,
хвост предыдущего Render 11,7611 мс, остаток 0,1008 мс.
GPU queue RenderGraph p95 3,9035 мс. Физический показ открыт.
[Нативная шкала](CURRENT_RELEASE_TRAVERSAL_EVIDENCE.md#нативная-общая-шкала-кадра)

Alpha базовый код `d6b3ed4` прошёл 32 release проверки
(world/cooker/material cache/batches). Исходный Alpha Lab и
общий штатный capture-spawn соединены в `ca17fa4`.
Ownership compiler перешло в объединённую ветку. Данные
V6 и существующие pin-сцены сохранены. Изображения и проверка
полного cook / pack/loose ожидаются после сборки.

Первый native Alpha Lab `ca17fa4` вернул 11 из 12 readback
только с цветом очистки, хотя `stream.ready` уже был выставлен.
Один кадр author показал решётку и обе панели. Сравнение пустых
кадров не засчитывается. В route уже есть повтор до появления
вариации пикселей после GPU readiness. Capture-spawn должен
переиспользовать эту проверку, повторять в пределах прежнего
timeout и публиковать PNG только после непустого readback.
Повторная приёмка требует двух ракурсов и совпадения cooked
loose с pack, проверки отверстий и порядка Blend контрольными
кадрами, а также защиты существующего файла.

`7e2f8d3` прошёл четыре release теста захвата и нативный
контроль обеих поз на RTX 4070/Vulkan. Все 12 PNG содержат
сцену. Authoring loose, cooked loose и pack совпали побайтно
в каждой позе. Контроли подтвердили видимый сквозь решётку фон,
пропускание 0,447–0,452 у одиночных панелей и
0,205 в перекрытии, ближнюю розовую панель поверх дальней.
Повтор с существующим путём сохранил PNG. Карты теней в
этом срезе выключены. Стенд передан для проверки skinning.
[Проверка Alpha Lab](ALPHA_LAB_EVIDENCE.md)

При source review skinned-примера нашли две закрытые операции
`RenderBin::is_empty` и совпадение путей диагностики раннего и
позднего shadow pass. Публичный счётчик показывает очередь
direct bins и экземпляры. Для GPU-длительностей нужны точные
пути, пары замеров и покрытие. Готовность материалов и
деформацию проверяем независимо на картинках.

`9adf2b1` прошёл нативные offscreen Vulkan случаи 1, 512,
5 000 и контроль CPU-подготовки на 512. У 5 000 веток все
skin offsets и staged позы уникальны, одна группа в очереди
основного вида и одна каскада. Из 180 CPU строк получено
174 GPU-пары. p95 CPU Update 2,1053 мс, система поз 0,4603 мс,
GPU opaque 0,3103 мс и ранний shadow pass 0,1833 мс. Три PNG
у 512 совпали между CPU/GPU-подготовкой. Подтверждены деформация
и изменение тени. Пример интегрирован без изменений runtime.
[Проверка skinning](SKINNED_LOAD_EVIDENCE.md)

Для нагрузки с alpha нужен отдельный opt-in вариант
генератора exterior. Сохраняем число, ID и X/Z размещений,
terrain, траву, воду и маршрут. После landmark выбираем одну
стабильную позицию в блоке из 16. В каждом восьмом блоке
она получает Blend, в остальных маску. Разные смещения
в блоках охватывают плотные кластеры и рассеянные позиции. Используем
ту же RGBA-решётку Alpha Lab, Blend задаёт непрозрачность
материала. Проверяем стабильность старого режима, точный
состав материалов и одинаковый cooked snapshot через pack
и loose. Отдельный пролёт у горизонта покажет нагрузку
смешанной сцены. Стенд остаётся за skinning до конца прогона.

В `5ccf063` два release теста генератора прошли. Старый режим
совпал по всем 100 файлам и stdout со сборкой без опции.
Из 200 000 размещений 10 933 Mask и 1 561 Blend. Все ID, X/Z
и повороты совпали с исходным вариантом. 97 исходных текстур.
Pack и cooked loose совпали по 9 658 ключам и 193 509 364 B.
Основной `3e8b3ad` идентичен проверенному по исходникам и данным.
Стенд передан на парный 3440×1440 пролёт с камерой у горизонта.
[Команды](EXTERIOR_STRESS_PLAN.md) · [Верификация данных](../../../local-data/exterior-stress-alpha-a4d9fcd/verification.txt)

Пара 3440×1440/120 Гц завершена тем же viewer `7e2f8d3`.
Порядок opaque → mixed, 5 853/5 832 accepted movement, 0 holds
и 0 потерь таймингов. App interval p95 13,323/13,356 мс,
Game p95 1,4396/2,0292 мс, GPU graph 3,9055/3,7745 мс.
Рабочий набор процесса до 697,53/787,58 МиБ. Первое полное
GPU readback от запуска 3,104–3,343/3,355–3,598 с. Подтверждены
96/97 mip, 97 terrain owners и 2 mesh LOD в каждом запуске.
Сырые хеши pack совпали до и после. Разные формы панелей и
исходных мешей входят в дельту. Полный Tamriel остаётся открыт.
[Пролёт со смешанными материалами](EXTERIOR_STRESS_EVIDENCE.md#горизонтальный-пролёт-со-смешанными-alpha-материалами)

Финальный `a1fd2b4` и эквивалентный интегрированный `d17ec83`
содержат только lint-правки примера поверх `5ccf063`. `fmt`, 197
workspace release tests и строгий workspace Clippy прошли. Четыре
Vulkan случая повторены, все 12 PNG попарно идентичны. Повтор на
5 000 дал p95 App Update 2,0977 мс, CPU позы 0,4474 мс, GPU opaque
0,3113 мс и раннюю тень 0,1843 мс. Стенд освобождён. Goal active.
[Повторная проверка](../../../artifacts/skinned-load/validation-02/final/verified-summary.json)

### 2026-11-20. Прерывание публикации pack и бюджет стриминга

Предыдущий ход изменил код и дал измерения на 200k, четыре
skinned-прогона и native alpha round trip. Текущий `0ad921b`
чист, ignore для materials/examples/local-data/artifacts работает.

В VFS покрыт возврат ошибки при repack и конкуренция издателей.
Для обязательного сценария с прерыванием запускаем реальный
`mundus-pack repack` на малой авторской копии. Родитель удерживает
`catalog.lock`. Ожидаем законченный новый shard и готовый каталог
кандидата при старом `active.idx`. Убиваем только запущенный
нами дочерний процесс. Старый открытый mount читает свой срез,
после освобождения gate и новый mount видит старый срез. Повторный
repack публикует новый срез, прежний mount сохраняет старые байты.
Проверяем ограниченное ожидание и уборку дочернего процесса.
Такой контроль проверяет целостность публикации до `persist`.

Параллельное чтение исходников и архивного Tracy ищет измеримый
запас к 0,500 мс p95 frame-critical streaming. При выборе правки
нужны эквивалентные результаты demand, пиксели и измерения
двух одинаковых маршрутов. Порог и визуальные настройки прежние.

Кандидат для CPU replay — физический порядок записей в листьях
BVH. Сейчас лист читает ordinals, затем обращается к записям,
разбросанным по порядку авторинга. Проверим последовательный срез
после сборки дерева. Связь `subject(ordinal)` сохраняем обратным
индексом, в том числе для записей вне BVH. Арифметика, порядок
проекций, floor каждого слота и внешний порядок размещений прежние.
Полную копию массива записей при перестановке не выделяем.
Два CPU replay на 5k/200k и независимые полные сканы должны
подтвердить точный результат. У 200k требуется выигрыш p95 от
0,025 мс в обоих повторах. Строительство и память измеряем отдельно.
После CPU stage решаем о проверке на нативном маршруте.

На `797517f` штатный дочерний `mundus-pack` остановлен при
удерживаемом `catalog.lock`. Временный каталог и shard совпали
с контрольным repack. После kill и wait старый открытый mount и
повторно открытый mount в тестовом процессе читают старый набор.
Повтор публикует новый набор без нового shard. Мутация с ранней
заменой каталога упала на нужном assertion. Прошли 12 release-тестов
VFS, строгий Clippy, fmt и 20 повторов. Тест интегрирован в `7e278cc`.
[Проверка прерывания](PACK_LOOSE_RUNTIME_EVIDENCE.md#прерывание-repack-до-замены-каталога)

CPU replay `1a9cd8f` с production-кандидатом `4d3144e` прошёл
по 216 поз и 36 независимых полных сканов для pack 5k/200k.
Сошлись все упорядоченные проекции, значения границ по битам,
карты слотов, исходные ordinals и архивные хеши карт. У 200k
p95 взятых замеров 0,3875→0,3510 и 0,3847→0,3492 мс.
На 5k выигрыш около 0,001 мс. Медиана построения выросла
примерно на 5 мс. Ёмкость постоянного ordinal map
2 097 152→1 600 000 B, пик двух массивов 3 697 152 B.
Выигрыш проходит порог для нативной проверки. Следующий gate
сравнивает `aa13849` и новый production-only commit в двух
штатных release Tracy на одном 200k pack, с точными GPU-кадрами.
Измеряется сумма пяти последовательных scope при 0° и 60/75 м/с.
[Артефакты replay](../../../artifacts/demand-leaf-locality/)

Нативная пара `aa13849`→`31006b4` завершилась нормально.
По 3 290/3 288 кадрам движения CPU streaming p95
0,497842→0,427380 мс, p99 0,578350→0,499480 мс. В обеих
записях 0 moving выбросов >2 мс. Все три PNG и checkpoint
texture mip, mesh LOD и terrain ownership совпали. West p95
0,513492→0,451580 мс. East core holds 5→7. Пик рабочего
набора 847,33→846,53 МиБ, coarse readback от часов маршрута
1,548→1,616 с. В базовой выборке foreground остался разрыв
9,244 с на востоке. Физический показ остаётся открытым.
`fmt`, 199 release-тестов workspace и строгий Clippy прошли
на точном кандидате. В основной ветке эквивалент `67880da`.
[Нативная проверка](PLACEMENT_BVH_LAYOUT_EVIDENCE.md#нативный-контроль-стриминга)

### 2026-11-20. Сверка актуального release в редакторе и длительном обходе

Предыдущий ход изменил BVH, добавил проверку прерывания repack
и подтвердил CPU-бюджет одним нативным A/B. В этом ходе фиксируем
одну обычную сборку viewer/cooker на чистом `71edc86` для обоих
сценариев, сохраняя прежние входы и все пороги приёмки.

Первый сценарий воспроизводит чтение и сохранение Portal Lab:
привязка stable ID и marker, Undo/Redo, Height/Smooth/Paint по две
стороны шва, Save V7, отдельный авторский viewer, incremental
cook/repack и обычный pack viewer. Проверяем исходные файлы,
неизменный повтор cook, высоты/материалы и ROI, проходы туда и
обратно. Тест интерфейса использует production egui widgets.

Второй сценарий использует тот же обычный viewer с 200k pack.
Шесть кругов, 3440×1440, горизонт 0°, 60/75 м/с, прежние бюджеты;
GPU timestamps связываем с CPU у того же `flight_row`. После
прогрева проверяем свыше 300 с accepted movement, точные
стартовые mip/owners/LOD, readback, диапазоны чтения, eviction
и reload, пик и поздние окна RAM/WDDM и отсутствие потерь
записи. Состояние файлового кэша и границу метрик показа
описываем отдельно. Нативные процессы запускаются последовательно.

Редактор `71edc86` прошёл 13 команд. List selection, V7 Save и
отдельные GPU reopen/pack подтверждают stable ID, base, marker
и позу sculpture-west X −2,2→−1,7 м. Оба runtime прошли портал
в двух направлениях. Оракул подтвердил 1 734 вершины, две
изменённые страницы, 13 граничных семплов и семь точных швов.
ROI 310×190 совпал reopen/pack, от исходника изменились
10 225 пикселей. Incremental pack записал 35 199 B, повтор 0 B.
Все семь исходных файлов сохранили SHA. Ray pick открыт.
[Отчёт](../../../artifacts/current-71edc86/editor/run-71edc86-1/report.json)

В `Editor::placement` раскрытый ComboBox создаёт N виджетов,
а выбранный ID ищется линейно каждый кадр панели. Кандидат
в отдельной ветке сохраняет ComboBox и авторский порядок.
Внутренняя прокрутка egui задаёт clip rect, создаём только
попавшие туда строки и сохраняем полный размер scroll content.
Выбранный ID связан с проверяемым ordinal. Проверка ID на том
же ordinal работает за O(1), после переупорядочивания однажды
находим его заново. Выгрузка комнаты сохраняет выбор. После
редактирования и перестановки запрещено менять чужую запись.
Нужны штатный widget round trip и реальный 200k вход с подсчётом
созданных строк и выбором конца списка. Исходник готовим без
компиляции и GPU во время шестикругового прогона.
