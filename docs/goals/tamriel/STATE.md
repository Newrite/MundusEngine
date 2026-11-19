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
| INPUT | BLOCKED | Целевой пакет Skyrim не инвентаризован для импорта. У авторского среза есть SHA-256 исходных records. |
| WORLD | BLOCKED | Полнота существующего Tamriel недоступна для реализации в заданном объёме. Авторский срез содержит два собственных пространства. |
| COOK | OPEN | Правка живого редактора обновила 4/12 LOD, сохранила оба scene products и записала 13 032 B. Такой же объём правки стыка измерен на оригинальном корпусе 4 096 страниц. Full-world cook и масштабирование рабочих потоков остаются открытыми. |
| PACK | OPEN | Raw pack V1 и cooked loose через общий VFS. Все 22 PNG также совпали с authoring. Проверены mip/LOD ranges, terrain page reads, warm A/B на 4 096 ресурсах, большие offsets и атомарный repack. Cold I/O и целевой corpus остаются открытыми. |
| VISUAL | OPEN | На World V5 подтверждены coarse и fine terrain, их общий край, вода, трава, тени и PBR-текстуры. Полный exterior остаётся открытым. |
| STREAM | OPEN | На `3a47e79` подтверждены три круга по корпусу из 4096 страниц, непрерывное ядро 3×3, peak 25 coarse и 9 fine. При 46 560 B шаг ждёт, сохраняя ядро. 310 координат прошли release и reload в основном pack-прогоне. Дальнее покрытие и целевая нагрузка открыты. |
| TEXTURE | OPEN | В авторском срезе подтверждены реальные GPU mip upgrade/downgrade, чтение диапазонов в обоих backend, ограничение резерва, безопасная отмена и освобождение. На целевом наборе текстуры не проверены. |
| PORTAL | OPEN | Два перехода, позднее удержание и повтор после editor/cook/repack. Главная и portal камеры делят GPU-текстуру и mesh handle. Directional shadow batches проверяются после смены вида. Ограничение один RTT. Телеметрия полной стоимости и смена endpoints в UI остаются открытыми. |
| PERF | BLOCKED | За 308 с при 3440×1440 PresentMon измерил p95 показа 8,347 мс, CPU Busy 8,246 мс и GPU Time 6,935 мс. p95 Bevy Update 8,906 мс. Пик RAM процесса 633,47 MiB. Максимумы RAM и VRAM после прогрева стабильны на этом корпусе. Порог целевого мира остаётся открытым. |
| START | BLOCKED | На прогретом исходном pack локальное покрытие готово за 2,194 с, первый readback за 2,368 с. Прежний viewer не помещал обязательное покрытие в 110 000 B на том же корпусе. Cold I/O и полный целевой мир открыты. |
| EDITOR | OPEN | На `3a47e79` повторены live brush/undo/redo/save, whole-group GPU handoff и удержание шести старых страниц под 25 000 B. Repack после сохранения и перезапуска дал равный SHA-256 кадра. Остаются редактор большого пространства и целевой вход. |
| IDENTITY | OPEN | В авторском срезе стабильный base/placement/marker пережил общий opaque bin, LOD, culling, eviction, reload и sparse edit. Компактная подача больших статических групп и picking в плотной сцене остаются открытыми. |
| QUALITY | OPEN | На `3a47e79` прошли 99 тестов, форматирование, строгий Clippy, четыре полётных прогона и семь маршрутов Portal Lab. Два отрицательных контроля отклонили неполное ядро и attach без GPU подтверждения. Полный целевой набор не проверен. |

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

Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

На контрольных кадрах видна граница локального окна. Следующая задача
для больших пространств — адресуемый средний и дальний terrain LOD с
проверкой переходов. Далее остаются пространственный отбор больших
наборов травы, компактные статические batches, стоимость портала и
полноразмерные замеры на согласованном входе. Первичная публикация
terrain в редакторе ещё пропорциональна размеру комнаты.

[План покрытия](TERRAIN_COVERAGE_PLAN.md) · [Текущие доказательства](TERRAIN_COVERAGE_EVIDENCE.md)

Исходная Goal остаётся открытой. Для полномасштабной приёмки требуется
согласованный целевой мир с допустимым содержимым.

Пользователь попросил проверить Tracy и вынести бюджеты в конфиг.
Этап исполнения записан в [плане измерений и конфигурации](MEASUREMENT_CONFIG_PLAN.md).
PresentMon остаётся источником интервалов показа. Дальний terrain
и его формат проектируются отдельно.
Настройки viewer и Tracy интегрированы в `ab8ab9c` и `9a034e9`.
Обычная сборка остаётся основой замера PresentMon. Живой захват
подтвердил 17 зон, p95 Update streaming 0,118 мс на исходном
корпусе и отдельный выброс room request на Portal Lab.
[Отчёт профилирования](PROFILING_EVIDENCE.md)

World V6 cooker, геометрия стыков и GPU-резидентность дальнего
terrain разработаны в отдельных worktrees. На оригинальном корпусе
подготовлены 1365 дальних tiles и эквивалентные pack/loose.
[План проверок дальнего покрытия](TERRAIN_OVERVIEW_PLAN.md)
