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
| COOK | OPEN | V6 cook корпуса 1025×1025 построил 8192 базовых и 1365 дальних payload за 27,96 с. Повтор записал 0 B. Правка стыка обновила 4 продукта на 13 032 B, все дальние extents сохранились. Тест отдельного сохранённого семпла и normal halo обновляет 6/9 дальних tiles. Целевой full-world cook открыт. |
| PACK | OPEN | Raw pack V1 через общий VFS. Для V6 побайтно совпали pack и cooked loose по 9559 ключам и 31 038 965 B. Оба режима проверены на GPU. Cold I/O и полный целевой corpus открыты. |
| VISUAL | OPEN | V6 заменил границу ближнего окна полным дальним покрытием на исходной сетке. Во всех шести midpoint readbacks 0 фоновых пикселей внутри проекции. Portal Lab повторно подтвердил воду, траву, PBR и тени. Полный exterior открыт. |
| STREAM | OPEN | `59ec9fa` подтвердил 176 атомарных публикаций и 606 повторных появлений дальних вариантов после GPU release. Пик overview 1 781 952 B при лимите 2 097 152 B. При лимите 12 000 B старый полноценный корень выдержал 115 удержанных замен. Точный целевой спрос остаётся открытым. |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | Два перехода, позднее удержание и повтор после editor/cook/repack. Главная и portal камеры делят GPU-текстуру и mesh handle. Ограничение один RTT. Новый замер Portal Lab при той же позе дал дельту GPU Busy 0,15–0,16 мс по медиане и 166 324 B логического резерва активов. Физическая дельта, разделение камер в трассе и смена endpoints в UI открыты. [Стоимость портала](PORTAL_COST_EVIDENCE.md) |
| PERF | BLOCKED | Парный release `a7d42fe` при 3440×1440 дал p95 Update 8,594/8,578 мс, CPU Busy 8,225/8,234 мс и фактический показ 8,344/8,351 мс с overview и в контроле. Скачок короткой пары до двух периодов экрана не воспроизвёлся в длинной паре с наблюдаемым foreground. Причина неизвестна. Целевой пресет, порог и dataset не заменены. [Доказательства](FRAME_PACING_EVIDENCE.md) |
| START | BLOCKED | Прогретый V6 release pack `a7d42fe` дал первое обязательное ближнее покрытие за 0,980 с и GPU readback за 1,013 с с overview. Именованная проба DiskIO/FileIO WPR вернула `0x80070005`. Холодный запуск, cache miss шейдеров и данные целевого мира открыты. |
| EDITOR | OPEN | На `5e9d395` повторены brush/undo/redo/save, атомарная смена стыка и удержание старой геометрии при 25 000 B. Кадр после V6 repack и перезапуска совпал с live по SHA‑256. Редактор большого пространства ещё открыт. |
| IDENTITY | OPEN | В авторском срезе стабильный base/placement/marker пережил общий opaque bin, LOD, culling, eviction, reload и sparse edit. Компактная подача больших статических групп и picking в плотной сцене остаются открытыми. |
| QUALITY | OPEN | На `5e9d395` прошли 130 тестов, форматирование, строгий Clippy обычной и Tracy-конфигурации, семь GPU-маршрутов и 66 побайтных сравнений PNG на Portal Lab. Валидатор overview подтвердил семь контролей на `a7d42fe`. Полный целевой набор открыт. |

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

Остаются компактные статические batches, cold I/O и большой editor.
Стартовая публикация terrain
в редакторе всё ещё пропорциональна размеру комнаты. При повторе
скачка времени показа записать `Window.focused` на кадр. Сохранённые
профили ранних фаз дают CPU-распределения без отметки скачка.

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
`terrain_overview_runtime` · Astra / high
разобрал потоковый редактор большого рельефа. Зафиксирован
[план редактора](LARGE_TERRAIN_EDITOR_PLAN.md). Начат контракт
канонического снимка меша и хеша V6. Worktree
`.worktrees/terrain-overview-runtime`, ветка `work/large-terrain-editor`.
Промежуточный `a33f8af` на этой ветке даёт snapshot с каноническими
байтами и digest, подтверждён 43 тестами world и строгим Clippy.

Атомарная публикация большой комнаты начата с `da9a8fe`.
Канонический снимок перенесён в worktree `.worktrees/terrain-overview-runtime`,
ветка `work/large-terrain-publication`, commit `1428496`.
`terrain_overview_runtime` · Astra / high ведёт runtime и обе GPU аренды.
`terrain_sample_deltas` · Sol / high ведёт уведомление WorldEditor
в `.worktrees/terrain-edit-world`, ветка `work/terrain-sample-deltas`.
`large_editor_proof` · Sol / high ведёт сценарий и GPU oracle
в `.worktrees/terrain-overview-proof`, ветка `work/large-terrain-edit-proof`.
В план добавлены контракты источников, точка общей публикации и
идентичные позиции readback. Доказательство потребует полного
локального editor/cook/restart на конкретном кодовом commit.

Уведомление авторинга `dbb3bbd8` проверено в World и включено в
`work/large-terrain-publication` как `6b52b22`. Там же runtime
`4ea117c` и `da1ae07` прошёл 66 viewer unit-тестов и Clippy.
Независимое ревью и реальный GPU oracle идут перед интеграцией.

Кандидат объединён в `.worktrees/frame-pacing-analysis`, ветка
`work/large-terrain-integration`. На `d803b0f` release-прогоны
live и hold завершились на авторском корпусе из 4096 страниц.
Стартовое ближнее покрытие 1,055 с, первый смешанный cut 1,555 с.
При лимите overview 1 150 000 B вид после движения и возврата
совпал с прежними near/far PNG. Слои live и hold совпали по SHA-256.
Эти smoke прогоны находятся в `artifacts/large-terrain-transaction`.

Независимое ревью нашло сравнение signed zero числовым равенством
при сохранении и pending coalescing и ранний статус settled при
вывешенной аренде overview. Исправления проверяются в
`work/large-terrain-publication`. На кандидате сохранение 14 518
правок дало интервал кадра 1,756 с. Внесён буфер записи JSON,
команда Save сохраняет flush, fsync и атомарную замену. Кандидат
`9e597ce` включает эту правку, инструмент проверки readback и
отдельную отметку окончания открытия авторского источника.

Кандидат должен повторить live, hold, reopen и pack/cooked loose,
прогнать независимый валидатор и Portal Lab на финальном commit.
