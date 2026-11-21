# Почему Coastal Highlands иногда удерживает движение

На двух сохранённых прогонах `4e522a6` большинство удержаний пересекает одну границу расписания. Перед проверкой движения все недостающие coarse pages уже имели подтверждённые render assets. В том же Update после проверки terrain прикрепил именно эти поколения к комнате. Это произошло в 35 из 51 удержаний обычного release и в 37 из 51 с Tracy. Эти доли дают основание проверить более раннюю публикацию. Её выигрыш по времени требует отдельного A/B.

## Сопоставление по кадрам

Flight drive считывает coverage до `portal::advance`. Terrain update увеличивает свой порядковый номер ровно раз за Update. Flight record пишет actual pose и счётчик резидентных страниц после terrain update. Поэтому события кадра N−1 уже доступны проверке шага N, а attach кадра N учитывается в actual coverage N. Код привязан к `a2715bc`. [Расписание](../../../crates/mundus-viewer/src/main.rs#L552) · [Drive и record](../../../crates/mundus-viewer/src/route/terrain_flight.rs#L844) · [Terrain update](../../../crates/mundus-viewer/src/terrain.rs#L1912)

Офлайн-воспроизведение проверяет число привязанных coarse pages **в каждой строке**, все proposed и actual core в движении, переходы поколений от запроса до attach и поколение при снятии. Ключ наблюдения включает пространство, координату и поколение. `gpu_ready` фиксируется в ExtractSchedule при наличии ожидаемых mesh, slices, image и material. Это подтверждение Bevy render resources. Аппаратный fence, показ страницы на экране и передача последнего байта по PCIe этим событием не измеряются. [Проверка allocations](../../../crates/mundus-viewer/src/terrain.rs#L139) · [Наблюдение при extract](../../../crates/mundus-viewer/src/render.rs#L74)

| Прогон на 3440×1440, sweep | Обычный | Tracy |
|---|---:|---:|
| Строки flight и CPU/GPU timeline | 3444 | 3126 |
| Принятые строки движения | 3207 | 2873 |
| Удержанные строки, восток / запад | 11 / 40 | 10 / 41 |
| Сумма интервалов recorder у удержанных строк, мс | 4289,049 | 4134,080 |
| Удержания со всеми недостающими страницами ready до guard и attach того же поколения в этом Update | 35 | 37 |
| Последнее событие недостающей страницы, request / uploaded / gpu_ready | 2 / 14 / 41 | 2 / 12 / 43 |
| CPU Game p50 / p95 у удержаний, мс | 6,07 / 7,23 | 6,45 / 7,76 |
| GPU Graph p50 / p95 у удержаний, мс | 80,67 / 105,09 | 77,27 / 101,20 |
| CPU Game p50 / p95 у принятых перемещений, мс | 4,65 / 6,39 | 5,11 / 6,81 |
| GPU Graph p50 / p95 у принятых перемещений, мс | 36,64 / 68,61 | 39,47 / 72,18 |

В каждом запуске комната была готова на всех удержаниях. В 48 строках отсутствовала одна из девяти страниц, в трёх ещё по три. Отсюда 57 наблюдений на 51 строку. В Tracy поколение 53 страницы (7, 81) запросили в кадре 201, приняли результат worker и создали assets в 202, подтвердили при extract 203, прикрепили после удержания 204. В обычном прогоне это кадры 185, 186, 187 и 188. Game interval и GPU Graph одного логического кадра могут перекрываться с конвейером соседних кадров. Сумма recorder intervals описывает кадры с удержанием, а разница между группами также включает направление, положение, длительность предыдущего шага и изменившийся спрос. Прямой оценки устранимого времени здесь нет. [Обычный прогон](../../../artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6/ordinary/route) · [Tracy](../../../artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6/tracy/route)

Для повторения из основного checkout указать исходный layout measured pack. Здесь origin (0, 0), 2561² samples с spacing 4 м, по 16 интервалов на страницу, 160² страниц шириной 64 м. Анализатор работает с cooked local terrain и текущими lifecycle events, проверяет получившиеся координаты по всей записи. [Параметры корпуса](../../../artifacts/coastal-highlands/native/preflight-continental-final.json) · [Модель страницы](../../../crates/mundus-world/src/terrain_pages.rs#L85)

```powershell
$baseline = 'artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6'
foreach ($mode in 'ordinary','tracy') {
    python tools/analyze_terrain_holds.py "$baseline/$mode/route" --origin 0 0 --page-width 64 --page-counts 160 160
    python tools/verify_frame_timeline.py "$baseline/$mode/route"
}
```

## Что проверено в первоисточниках

Номера страниц ниже однобазные по PDF. Текстовые номера соответствуют исходным файлам в локальном каталоге [materials](../../../materials).

| Оригинал | Механизм и граница применения |
|---|---|
| Fahner, *Streaming the World of Horizon Zero Dawn*, с. 18, 20, 29–33, 48 | Порядок DAG и refcounts допускают переиспользование уже загруженного ресурса. Конвертер строит prefetch lists, runtime держит индекс и дескрипторы pack открытыми. В Mundus повторный I/O проверить по ключу и фактически прочитанным байтам. Для уже подтверждённого поколения эта мера не сокращает задержку публикации. |
| Marcelis, *Scaling Tools for Millions of Assets for Horizon Forbidden West*, с. 13, 24, 28, 60, 67, 82 | Asset Indexer хранит атрибуты, хэши и обратные ссылки; готовые extracts позволяют валидировать зависимости и обновлять кэш без открытия каждого исходника. Это аргумент для отдельного замера индекса и числа открытий при импорте и старте. Один готовый GPU asset после пересечения страницы такой индекс повторно разрешать не требуется. |
| Ruskin, *Sunset Overdrive*, с. 67, 72, 119, 123, 124–133 | Движение через одну границу запрашивает несколько соседей. Крупные всплески дали fixup и инициализация, массовое уничтожение тоже заняло кадр. У Mundus переход требует готового полного 3×3 core, точное число недостающих страниц измеримо. Дальний proxy сам по себе этот контракт не выполняет. |
| Bentley, *Ghost of Tsushima*, с. 47, 61, 72–76, 93, 103–104 | Кэш импорта, повторяемая сетка с исправлением стыков, отдельные низкие mip и общие заголовки с диапазонами LOD решают разные задачи. Для measured coarse pages есть VFS range, ready, attach и release. Рендер травы и indirect к отдельному coarse guard не относятся. |
| Asirvatham и Hoppe, *GPU-Based Geometry Clipmaps*, с. 3, 5, 8, 13–15 | Footprints и elevation обновляются отдельно, при сдвиге сетки меняются полосы, между уровнями нужны бесшовные переходы. Альтернативу текущему terrain path стоит сравнить по изменённым байтам и площади обновления на steady traverse, развороте и скачке позиции. Здесь есть готовые страницы, которым полная замена формата не нужна. |
| *The Road to 60 fps in The Witcher 4*, строки 73–97, 109–123, 149–155, 356–361 | Авторы привязывают зависимости к Game N, Render N−1, GPU N−2 и выделяют возврат на основной поток для finalization. Bevy использует свою глубину конвейера. В этой проверке связь устанавливают recorder ordinal и поколение, отдельно от timings очереди и показа. Camera cut требует отдельного сценария для истории видимости. |
| Pustovoitov, *GPU-driven instancing*, строки 30–40, 127–148, 158–181, 194 | Рендер-представление можно сплющить, сохранить picking ID и раздельные static/dynamic обновления, учитывать pipeline grouping и повторную работу каждого view. Mundus уже готовит разделяемые страницы инстансов. Измерять write calls и dirty ranges до разработки нового indirect path. |
| Burns и Hunt, *The Visibility Buffer*, с. 3–7, 10–12; Engel, *The filtered and culled Visibility Buffer*, с. 17, 26–29, 41, 46–49, 55, 60 | Видимость и shading можно разделить по ID примитива; требуются выборка материала, worklists и отдельная обработка прозрачности. У Engel compute и compaction стоят времени, несколько видов могут переиспользовать чтение geometry при собственных масках видимости. Для masked крон, теней и портала потребуются корректность и измерения на текущем адаптере. |

Flax проверен по локальному `examples/flaxengine`, origin `https://github.com/flaxengine/flaxengine`, revision `533d9332f34a98f1e858203cfca390ac94538c45`, `LICENSE.md` ссылается на Flax EULA. В `Source/Engine/Streaming/Streaming.cpp:116–182` есть отдельные target, allocated и current residency, запуск resize и последующая задача стриминга. Строки 225–251 ограничивают частоту и число ресурсов при обходе. Для Mundus переносимо разделение состояний; уже существующие бюджеты байтов и времени сохраняют значение при неодинаковых размерах страниц. `Graphics/Textures/StreamingTexture.cpp:320–405` сохраняет источник при resize, удерживает данные на время mip-task, проверяет allocation и pitch. `Renderer/RenderList.cpp:903–941, 972–1036, 1101–1124` группирует совместимые вызовы и выбирает direct/indirect по представлению и поддержке устройства. `Engine/Engine/Engine.cpp:224–245, 352–375` разделяет update, fixed и draw и запускает UpdateGraph внутри update. Это не измерение расписания Mundus. [Исходник Flax](https://github.com/FlaxEngine/FlaxEngine/tree/533d9332f34a98f1e858203cfca390ac94538c45/Source/Engine)

В отдельном checkout `F:/FlaxEngine Research/FlaxEngine` проверен `0316d42af9ff13541cc9f479e104e13403b06df5` с origin FlaxEngine и remote `Newrite/FlaxEngine`. Этот вариант в `Streaming.cpp:118–182` проверяет `CanBeUpdated()` и сохраняет разделение residency; в файле также есть локальные mixed-address samplers. Публичной немедленной обёртки `Streaming::UpdateResource` из checkout примеров в этой версии нет. `RenderList.cpp:793, 1066–1090` и `Engine.cpp:363` подтверждают группировку вызовов, indirect draw и вызов UpdateGraph. Указанные файлы этой копии чисты по Git.

В Mundus общий projected demand обслуживает main и portal, geometry ограничивает планирование по elapsed time, texture хранит read/upload reservation до публикации либо discard. Coarse terrain имеет отдельные bounded jobs, headroom для обязательного шага и поколение для каждого worker build. Изменение готового terrain attachment следует ограничить владельцем страницы и актуальным спросом, сохранив существующие VFS и жизненный цикл других ресурсов. [Demand](../../../crates/mundus-viewer/src/stream/demand.rs#L141) · [Geometry](../../../crates/mundus-viewer/src/geometry.rs#L734) · [Texture](../../../crates/mundus-viewer/src/texture.rs#L379) · [Terrain](../../../crates/mundus-viewer/src/terrain.rs#L1639)

В fork Bevy extract передаёт изменившиеся assets в render world, prepare может отложить asset при исчерпании байтов либо при `RetryNextUpdate`. `PipelinedRenderingPlugin` позволяет предыдущему render schedule перекрываться со следующим main schedule; extract ждёт доступный render world. В fork PBR extract статических инстансов сохраняет membership, prepare обновляет диапазоны общей страницы. Terrain `gpu_ready` и static-model prepare относятся к разным объектам. Характер нагрузки на принятом движении в Tracy иной: тени и main opaque составили 74,7% суммарного GPU Graph для 2871 сопоставленного кадра. Устранение одного guard не ускоряет само рисование этих проходов. [Render asset prepare](../../../vendor/bevy_render/src/render_asset.rs#L445) · [Pipeline](../../../vendor/bevy_render/src/pipelined_rendering.rs#L100) · [Static instances](../../../vendor/bevy_pbr/src/render/mesh/static_instances.rs#L312) · [GPU pass summary](../../../artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6/tracy/gpu-zones-summary.json)

## Следующие проверки по приоритету

1. Проверить раннюю публикацию **уже подтверждённых** локальных cooked coarse pages перед решением о перемещении. Сначала регрессии для stale generation, смены room root и направления, исчерпания reservation, пустой/полной очереди, стыков core и новых команд в этом Update. Готовность должна включать attach актуального поколения и сохранение единственного владельца draw. Случаи editor, portal redirect, bootstrap и неготовые ресурсы проверять по их собственным существующим правилам. Время публикации должно входить в затраты кадра, без дополнительного count limit и ожиданий на GPU.
2. Сравнить старую и новую сборку на одном pack, preset, viewport, пути, состоянии окна и режиме present в обоих порядках. Сверить **число и сумму** held, новую фазу события attach относительно guard, полный пробег, rendered coverage, retire/release, пик bytes, CPU и GPU p95/p99, startup и ground readback. После переноса attach потребуется записывать фазу в trace: прежний анализатор специально отвергает несовместимый порядок. Для строки, где всё ещё ждут render preparation, измерить возраст запроса и prepare/ack по тому же поколению. Увеличение read concurrency проверять только при подтверждённом ожидании чтения.
3. Раздельно воспроизвести straight, sweep, разворот, короткий резкий шаг, смену пространства и обычный ввод. Старые native captures `e96440f` дали 64/22 удержания на straight/sweep, `a13d5d3` — 34/10. В их terrain sidecar отсутствует событие uploaded между read и gpu_ready, поэтому стадийный replay выше к ним неприменим. Маршрут `4e522a6` задаёт 150/187,5 м/с и меняет ракурс на sweep. Обычный `portal::fly` использует клавиатуру 3/9 м/с, предел delta 0,1 с и правую кнопку для мыши. Профиль полёта отключает эту систему ввода. Задержку реального нажатия до показа следует измерять отдельным инструментом. [Старые native прогоны](COASTAL_HIGHLANDS.md) · [Интерактивный ввод](../../../crates/mundus-viewer/src/portal.rs#L169)
4. GPU-ветку проверять отдельно по теням, opaque, masked coverage и view workload, включая ground, foreground и возврат камеры. Для нового instancing/visibility path потребуется показать экономию на полной сцене после compute и compaction, корректность alpha и picking и отсутствие двойной геометрии. Для terrain clipmap нужны дополнительные результаты по upload bytes при редактировании/телепорте и сохранению авторских границ.

## План эксперимента перед изменением расписания

В baseline цепочка идёт от drive к guard, затем к terrain update и Extract. Экспериментальный переключатель в viewer config по умолчанию выключен. При включении ввод или flight сначала формирует предлагаемую позу. До guard Game проверяет ограниченный шаг, текущую комнату, пересечение портала и точный core новой позы, переносит готовый coarse job в настоящий draw через существующий attach. Flight снимает proposed coverage после этой публикации и до изменения позы. Ранний attach пишется с номером предстоящего terrain update и явной фазой, сохраняя прежний event и поколение для читателей полного кадра.

Работа ограничена существующими serial/coarse job slots, исходными read/GPU reservations и общим elapsed-time budget для этого Update. Никаких speculative reads. Раннее завершение допускается только для готовой активной cooked local комнаты, при совпадении root/revision и отсутствии dirty/edited данных. Ready=false, stale job, неподходящая координата, замена владельца, editor, bootstrap и пересечение портала проходят прежним путём. Контроли сравнения — та же программа, одинаковые данные и настройки, отличается один boolean.

### Нативная проверка изменённого порядка

Собирать и запускать последовательно по выделенному владельцем GPU интервалу. Из рабочей копии текущего коммита после сборки обычного release взять полный SHA и путь именно к этой сборке. Команды ниже создают независимые папки и используют тот же сборщик PresentMon и пассивного foreground, что в двух baseline captures.

```powershell
$root = 'F:/MundusEngine'
$base = "$root/artifacts/coastal-highlands/upstream-renderer-baseline/4e522a6"
$rev = git rev-parse HEAD
$viewer = (Resolve-Path target/release/mundus-viewer.exe).Path
$parent = "$root/artifacts/coastal-highlands/pre-motion-$rev"
New-Item -ItemType Directory -Path $parent -ErrorAction Stop | Out-Null
$env:WGPU_BACKEND = 'vulkan'
$env:MUNDUS_ROUTE_TRACY = '0'
foreach ($tag in 'off1','on1','on2','off2') {
    $cfg = Get-Content -Raw "$base/flight-config.json" | ConvertFrom-Json -AsHashtable
    $cfg.terrain_publish_before_motion = $tag.StartsWith('on')
    $file = "$parent/$tag.json"
    $cfg | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $file
    & "$base/measure-route.ps1" -Mount "$root/local-data/coastal-highlands/pack-continental-grounded" -Backend pack -SourceCommit $rev -Config $file -Pitch -4 -Altitude 250 -SweepRise 180 -Profile sweep -Speed 150 -Laps 1 -Evidence "$parent/$tag" -Viewer $viewer -PresentMon "$root/artifacts/terrain-flight-preflight/PresentMon-2.6.0-x64.exe" -TimeoutSeconds 260
    python -B tools/analyze_terrain_holds.py "$parent/$tag/route" --origin 0 0 --page-width 64 --page-counts 160 160
    python -B tools/verify_frame_timeline.py "$parent/$tag/route"
}
```

У новой фазы события `attach` поле `before_motion=true` и номер текущей строки полёта. Анализатор применяет эти записи до проверки proposed core, остальные события — после неё. Включённая пара должна показать ненулевые early attachments и принятые строки с этими поколениями. Сравнивать held, интервалы показа и долю foreground по одинаковым участкам. Эти команды задают эксперимент; результаты появятся после прогона.

Проверка реализации на CPU: `cargo test --locked --offline -j 4 -p mundus-viewer --bin mundus-viewer` с `CARGO_PROFILE_TEST_DEBUG=0` прошёл 194 теста, один помечен ignored. Регрессии проверяют удержание до реального bind, тот же generation при attach, устаревший запрос, заменённый room root/revision, editor epoch и dirty set, иной core, отсутствие GPU ack, пересечение портала и остаток общего бюджета. Зарезервированные байты остаются у существующего job. `cargo fmt -p mundus-viewer -- --check`, три теста фазового replay и timeline self-check прошли. Оба исходных прогона дают ноль ранних attach и прежние 35/37. Для сравнения CPU на новом бинарнике `terrain_update_ms` включает обе части Game-работы, а отдельная зона Tracy называется `streaming.publish_before_motion.terrain`. Нативный эффект переключателя пока не измерен.

## Цена повторного использования на полёте G1

На сохранённом GPU-прогоне G1 точный page-cache replay с бюджетом 1 МиБ сопоставил 151 из 1463 coarse requests с ранее снятой привязкой того же immutable cooked page (194 КиБ logical). Все 39 недостающих страниц на 33 западных удержаниях имели предыдущее выделение. На девяти восточных удержаниях все страницы встречались впервые. У 13 западных удержаний (1,163 с суммарных recorder intervals) хотя бы один текущий job ещё не получил gpu_ready. У остальных 20 доступно и раннее прикрепление из предыдущего эксперимента. Для G2 соответствующая независимая возможность — 12 из 31 западного удержания (1,059 с), для A1 — 13 из 32 (1,123 с), для A2 — 16 из 36 (1,418 с). Эта оценка сохраняет исходный порядок запросов. Реальное ускорение изменит камеры и расписание следующих строк.

Воспроизведение: `python -B tools/analyze_terrain_holds.py <G1/route> --origin 0 0 --page-width 64 --page-counts 160 160 --retained-coarse-bytes 1048576`. Модель хранит последний освобождённый привязанный coarse product в LRU под ограничением фактической стоимости страницы, потребляет его один раз при повторном запросе и отдельно считает наблюдения, уже объяснимые ранней публикацией. В G1 сумма исходного peak ledger и смоделированного idle состояния по одновременным строкам достигает 2,088 МиБ. Удержание 4 МиБ покрывает 630 запросов и те же самые 33 остановки. [Исходные native A/G](../../../artifacts/coastal-highlands/shadow-mask-cost/baseline-4e522a6/native-abba)

Texture G1 совершил 797 запросов, 642 принятых чтения дали 143,999 МиБ VFS, дополнительно 155 discard_read дали 10,104 МиБ. До GPU confirmation дошло 139,898 МиБ logical image payload, 118 изображений (7,903 МиБ) устарели затем. Медиана жизни привязанного tier до retire/evict — 1,665 с, p95 — 14,336 с. Пик GPU reservation 28,741 МиБ при 192 МиБ бюджета, ограниченных запросов не было. Exact-tier cache 16 МиБ на фиксированном G1 мог бы повторно использовать ранее подтверждённые объекты для 580 запросов (94,535 МиБ logical тех, которые дошли до prepare). В A1/G2 аналогично 96,172/94,543 МиБ. В другой записи Tracy весь Texture Update занял 44,16 мс за 3125 кадров, общий GpuImage prepare для всех видов Image — 202,23 мс. IO worker и целые интервалы до GPU-ready включают очереди и смену кадров. Данные VFS учитывают integrity blocks; здесь нет счётчика аппаратных чтений SSD или вызовов PCIe. В G1 material_source_bytes модели — ноль при 533,266 МиБ суммарных instance writes. Гипотеза экономии этих writes при повторном использовании texture этим не подтверждается.

В overview G1 5270 запросов, 2573 повторных exact key включая stitch mask. Все 75 обратных proposals запрашивали только известные продукты. При 32 МиБ inactive ceiling replay захватывает все повторы, 6,164 МиБ VFS и 25,375 МиБ logical подготовленных tiles. Пик суммы исходной reservation и холодных allocations 28,263 МиБ; p50 от retire до повторного запроса 61,3 с. При 1 МиБ только 103 попадания. Однородный G1 cut публиковался после target через p50/p95 389/1387 мс. Отдельный захват Tracy показывает 1,345 с работы 5270 worker builds по overview и 121,51 мс Game overview update за весь полёт. Это кандидат для ускорения возврата дальнего среза; guard движения проверяет ближнюю сетку.

### План владения перед реализацией

Сохранять только полностью подтверждённый coarse Allocation выходящей из окна страницы read-only cooked room. При снятии уничтожаются draw entity, связь со Stream и Fine/grass. Холодное владение хранит тот же Arc<PatchMesh>, image/material handles, исходные root, revision и generation, без render entity. На возврате источник и root сверяются со Stream, поколение возвращается к обычному attach. Проверить отдельно повтор при смене корня/редакции, dirty terrain и замене PageSource. Устаревшее и вытесненное владение уходит в существующий RetiredSurface: его samples, material и allocator учитываются до проверки release в Render. Вместимость холодного набора измеряется в байтах внутри общего terrain GPU budget. Под давлением новая обязательная работа получает приоритет; время действий разделяет существующий FrameBudget. Сравнить четыре независимых плеча на свежем одном бинарнике — оба выключены, только ранняя публикация, только retained coarse (1 МиБ), затем оба. Основные критерии: полная связность кадра, валидность coverage и draw ownership, генерации и releases, сокращение западных hold/повторных prepare, matched GPU/present/CPU time и мониторинг working set/WDDM physical usage.

### Проверка четырёх режимов

Оба ключа независимы и по умолчанию выключены. В точном сравнении A1/P1 на 89a6 ранняя публикация уже сократила held с 46 до 2 и их интервалы с 3,868 до 0,160 с. Эти два интервала включали ещё не подтверждённые GPU uploads. Поэтому оценка 33 западных строк на старом G1 применима к исходной политике. Дополнительный эффект поверх ранней публикации измеряется отдельно.

Для четырёх плеч выполнить тот же `measure-route.ps1`, mount, скорость, свет, pitch, разрешение, shared terrain budget и проверки, что в команде выше. Заменить цикл по off/on и две строки настройки/имени файла следующим началом цикла. Запускать в PowerShell 7 на одном freshly built release с отдельным пустым каталогом `$parent`.

```powershell
foreach ($tag in 'base1','early1','cache1','both1','both2','cache2','early2','base2') {
    $cfg = Get-Content -Raw "$base/flight-config.json" | ConvertFrom-Json -AsHashtable
    $cfg.terrain_publish_before_motion = $tag -match '^(early|both)'
    $cfg.terrain_retained_coarse_bytes = if ($tag -match '^(cache|both)') { 1048576 } else { 0 }
    $file = "$parent/$tag.json"
    $cfg | ConvertTo-Json -Depth 32 | Set-Content -Encoding utf8NoBOM -LiteralPath $file
    & "$base/measure-route.ps1" -Mount "$root/local-data/coastal-highlands/pack-continental-grounded" -Backend pack -SourceCommit $rev -Config $file -Pitch -4 -Altitude 250 -SweepRise 180 -Profile sweep -Speed 150 -Laps 1 -Evidence "$parent/$tag" -Viewer $viewer -PresentMon "$root/artifacts/terrain-flight-preflight/PresentMon-2.6.0-x64.exe" -TimeoutSeconds 260
    python -B tools/analyze_terrain_holds.py "$parent/$tag/route" --origin 0 0 --page-width 64 --page-counts 160 160 --expect-retained-coarse-bytes $cfg.terrain_retained_coarse_bytes
    if ($LASTEXITCODE) { throw "coarse replay failed on $tag" }
    python -B tools/verify_frame_timeline.py "$parent/$tag/route"
    if ($LASTEXITCODE) { throw "timeline failed on $tag" }
}
```

`retain` убирает coarse draw из покрытия и передаёт тот же Allocation в inactive. Резерв остаётся общей платой за буферы. Возврат записывает `attach` на прежних generation и material_handle без нового чтения и upload. Для combined применяется и фазовый флаг `before_motion`. `retire_retained` снимает сильное владение, а `gpu_release` освобождает reservation после проверки Render. В каждой записи `retained_coarse_bytes` — подмножество `gpu_reserved_bytes`. Размер формы cooked coarse по исходной формуле поверхности меняется от 264 до 6636 байт для частичных страниц, полная 16×16 стоит 5340 байт. При заполненном inactive-кэше один выходящий draw может заменить один самый старый подходящий allocation. Если одного мало, новый draw идёт в обычное retirement. Вытеснение под давлением проходит отдельно с учётом фактического elapsed времени каждой операции. Replay воспроизводит вместимость и замену один к одному на историческом порядке запросов. Защита текущего и целевого core, изменения последующей траектории и конкурирующая новая нагрузка проверяются в живом исполнении.

`tools/analyze_terrain_holds.py` на фактической записи выводит reuse по каждой ноге, количество ранних reuse, peak inactive и ожидающие GPU release в конце. Сравнить base→cache и early→both отдельно по held, p95/p99 интервалов и подходам к тем же координатам. Сверить нулевые ошибки proposed/actual coverage на каждом кадре. Изменение физических GPU committed/working set измеряет системный профилировщик отдельно от логических `page_gpu_bytes`.

Headless-проверка runtime-кандидата — 199 тестов прошли, один помечен ignored. Проверены оба пути планировщика, ранний bind, бюджет и смена владельца, release, partial pages и отсутствие кэша в editor. Проверка исторического G1 после ограничения на замену один к одному сохранила 151 модельное попадание.
