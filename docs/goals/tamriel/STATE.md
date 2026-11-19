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
| PACK | OPEN | Raw pack V1 через общий VFS. На `5ed3795` после больших правок 9559 ключей и все 31 038 965 B совпали между repack и cooked loose. Оба режима проверены на GPU. Cold I/O и полный целевой corpus открыты. |
| VISUAL | OPEN | V6 заменил границу ближнего окна полным дальним покрытием на исходной сетке. Во всех шести midpoint readbacks 0 фоновых пикселей внутри проекции. Portal Lab повторно подтвердил воду, траву, PBR и тени. Полный exterior открыт. |
| STREAM | OPEN | `59ec9fa` подтвердил 176 атомарных публикаций и 606 повторных появлений дальних вариантов после GPU release. Пик overview 1 781 952 B при лимите 2 097 152 B. При лимите 12 000 B старый полноценный корень выдержал 115 удержанных замен. Точный целевой спрос остаётся открытым. |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | Два перехода, позднее удержание и повтор после editor/cook/repack. Главная и portal камеры делят GPU-текстуру и mesh handle. Ограничение один RTT. Новый замер Portal Lab при той же позе дал дельту GPU Busy 0,15–0,16 мс по медиане и 166 324 B логического резерва активов. Физическая дельта, разделение камер в трассе и смена endpoints в UI открыты. [Стоимость портала](PORTAL_COST_EVIDENCE.md) |
| PERF | BLOCKED | Длинный release `5ed3795` при 3440×1440 дал p95 Update 17,012 мс и показа 16,677 мс. Все 20 983 устойчивых foreground показов заняли один период, p95 8,345 мс. Переход к двойному интервалу совпал с потерей foreground в пределах одной выборки QPC. Отчёт содержит метрики маршрута целиком. [Доказательства](LARGE_TERRAIN_EDITOR_EVIDENCE.md) |
| START | BLOCKED | Прогретый V6 release pack `5ed3795` дал первое обязательное ближнее покрытие за 0,986 с и GPU readback за 1,019 с с overview. Именованная проба DiskIO/FileIO WPR вернула `0x80070005`. Холодный запуск, cache miss шейдеров и данные целевого мира открыты. |
| EDITOR | OPEN | `6c7b917` подтвердил ленивое открытие на 8/128 комнатах, undo/redo выгруженной комнаты без чтения и Save, reopen, cook. `5ed3795` подтвердил GPU-транзакцию большой кисти, hold, repack, loose и Portal Lab. Полный целевой мир ещё открыт. [Резидентность](AUTHORING_RESIDENCY_EVIDENCE.md) · [Большая кисть](LARGE_TERRAIN_EDITOR_EVIDENCE.md) |
| IDENTITY | OPEN | В авторском срезе стабильный base/placement/marker пережил общий opaque bin, LOD, culling, eviction, reload и sparse edit. Компактная подача больших статических групп и picking в плотной сцене остаются открытыми. |
| QUALITY | OPEN | На Rust-коде `5ed3795` прошли 140 тестов, форматирование, строгий Clippy обычной и Tracy-конфигурации, шесть больших и семь Portal Lab GPU-сценариев. Двенадцать отрицательных контролей валидаторов прошли. Полный целевой набор открыт. |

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
