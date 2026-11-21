# Аудит стриминга мира на Bevy

Сверено 22 ноября 2026 года с Mundus `422d236`, Bevy `0.20.1` и wgpu
`30.0.2`. Исходный [bevy_streaming.txt](../../../materials/bevy_streaming.txt)
содержит 285 строк. SHA-256
`a1ab8f82309ca3233d7c2c83bc4268d64071a3927586668a3d5466e3bc78bf74`.
Нативное свидетельство относится к `89a6dfd`. Код runtime между ним и
`422d236` совпадает. В последнем коммите меняются профиль и документы.

**Два измеренных узких места — смена LOD на развороте и допуск целой
комнаты.** Разворот переписывает данные 384 486 неизменившихся
инстансов. Terrain, mesh и texture payloads уже подгружаются частями.
Записи размещений всего экстерьера всё ещё читаются и готовятся одним
объектом. Обе проблемы независимы от floating origin. `big_space`
пригоден для точности иерархий. Его подключение имеет смысл после
проверки координат на целевом масштабе и всех потребителей позы.

## Видеоматериалы и контракты текущей версии

| Исходный фрагмент | Что подтверждает оригинал и как применять |
| --- | --- |
| Строки 4–8, чанки и гистерезис | Индекс чанка и владелец его сущностей упрощают активацию и снятие. `ChildOf` с linked-spawn запускает рекурсивную операцию над потомками при удалении. Стоимость зависит от числа детей и их hooks. Раздельные пороги входа и выхода уменьшают повторные запросы, но не доказывают готовность поверхности. [Bevy ChildOf](https://docs.rs/bevy/0.20.1/bevy/ecs/hierarchy/struct.ChildOf.html) |
| Строки 10–15, задачи и ассеты | `IoTaskPool` служит для I/O, `AsyncComputeTaskPool` для CPU-работы между обновлениями. `block_on(poll_once(&mut task))` опрашивает задачу без ожидания результата. В Bevy 0.20 для glTF применяется `WorldAssetRoot` c `GltfAssetLabel::Scene`. Сериализованные миры используют BSN/world serialization. Исторические имена и `.scn.ron` из заметки не описывают новый контракт. Сильные `Handle` удерживают ассет. CPU load state и render residency являются разными стадиями. [Пулы](https://docs.rs/bevy/0.20.1/bevy/tasks/index.html) · [glTF](https://docs.rs/bevy/0.20.1/bevy/gltf/index.html) · [Миграция сцен](https://bevy.org/learn/migration-guides/0-18-to-0-19/) · [AssetServer](https://docs.rs/bevy/0.20.1/bevy/asset/struct.AssetServer.html) |
| Строки 17–22, LOD и коллайдеры | Дальние представления можно держать без полной симуляции и мелких пропсов. `avian3d` и `bevy_rapier3d` предоставляют физические компоненты, а решение о готовности и времени их установки остаётся у игры. В графе Mundus такой физики сейчас нет. Пример с 50–100 спавнами заменяем проверкой фактического времени и стоимости самого `ApplyDeferred`. Лимиты суммарных байтов памяти и числа одновременно активных задач остаются отдельными ресурсными ограничениями. [Avian и версии](https://github.com/avianphysics/avian) · [Bevy Rapier](https://github.com/dimforge/bevy_rapier) · [FrameBudget](../../../crates/mundus-viewer/src/frame_budget.rs#L5) |
| Строки 24–123, GameFromScratch, 01:34–11:44 | Ролик показывает релиз 0.17. Версия 0.19 около 10:02 является оговоркой транскрипта. Solari и reference path tracer относятся к освещению, DLSS к реконструкции кадра. Feathers, headless widgets, observers, reflect, hotpatch и BSN относятся к инструментам и структуре данных. Light textures, атмосфера и градиенты меняют визуал. Frame-time graph помогает заметить выбросы. Ни одна из этих функций не задаёт правила загрузки мира. BVH виртуальной геометрии отсекает геометрию, а описание 0.17 прямо отмечает отсутствие asset streaming в той реализации. Tilemap Chunk в релизе относится к 2D. HTTP assets предоставляют транспорт и опциональный кэш, тогда как VFS Mundus задаёт ключи, целостность, overlay и range reads. [Видео](https://www.youtube.com/watch?v=7VuSzV_Gcsw) · [Релиз 0.17](https://bevy.org/news/bevy-0-17/) · [Релиз 0.20](https://bevy.org/news/bevy-0-20/) |
| Строки 146–282, Chris Biscardi, 01:11–16:23 | В ветках 0.14.2 и 0.15.3 `SpawnTerrain::apply` создаёт плоскость, вычисляет шум и normals, добавляет `Mesh` и спавнит на эксклюзивном `World`. Изменение dev optimization действительно может скрыть задержку этой малой сцены. Саму работу с главного потока это не переносит. При сдвиге окна 3×3 на один тайл шесть мешей остаются, три создаются. Эвикция ищет сущность по ссылке на mesh и снимает запись. Сэмплирование одной глобальной функции согласует высоту на шве. Из вычисления нормалей отдельно для каждого меша равенство нормалей и переходов LOD не следует. [Видео](https://www.youtube.com/watch?v=C2YnzykOVYM) · [Ветка 0.14](https://github.com/rust-adventure/yt-low-poly-terrain-bevy/blob/054d042bf4a63ad2dbf6679baef72accda3cfb08/src/main.rs#L120-L292) · [Ветка 0.15](https://github.com/rust-adventure/yt-low-poly-terrain-bevy/blob/028b35dd7ff1a7792757807acc8e0c29319e38a2/src/main.rs#L114-L283) |

У учебного чанка ширина 1000 м и плоскость центрирована. Для ячейки
с центром в нуле геометрический интервал равен `[-500, 500)`. Выражение
`(x / 1000).trunc()` выдаёт ключ 0 вплоть до почти ±1000 м. Например,
при −750 м оно выдаёт 0 вместо −1, при 750 м вместо 1. Для центрированных
ячеек соответствует `floor((x + 500) / 1000)` при явной полуоткрытой
границе. Для lower-left origin используется `floor((x - origin) / size)`.
Mundus в terrain page использует второй вариант, затем ограничивает
индекс границами layout. Передача точки за пределы самой комнаты остаётся
проверкой её bounds. `HashMap::extract_if` стабилен с Rust 1.88 и доступен
в установленном 1.100. Замена итератора сама по себе не вводит lifecycle.
[Исходник примера](https://github.com/rust-adventure/yt-low-poly-terrain-bevy/blob/054d042bf4a63ad2dbf6679baef72accda3cfb08/src/main.rs#L232-L290) ·
[Адресация terrain page](../../../crates/mundus-viewer/src/terrain/page.rs#L89) ·
[Rust extract_if](https://doc.rust-lang.org/std/collections/struct.HashMap.html#method.extract_if)

На актуальной ветке автора `300957d5` (Bevy 0.17.2) генерация идёт в
Tokio. `bevy_malek_async` даёт доступ к ECS для проверки и публикации.
Ключ смотрят один раз до генерации. Обе задачи для одного ключа могут
увидеть пустой кэш, а снятая из спроса задача может закончиться после
смены окна. Код публикации добавляет mesh и сущность без проверки
актуального запроса. Это вывод из возможного порядка операций, а не
результат нативного stress test автора. У Mundus на этой границе уже есть
root, revision и generation. Сохраняем эти проверки при разделении I/O,
decode и публикации. Исходники учебных веток прочитаны через GitHub;
в исторических ветках и основной tree не найдено файла лицензии.
[Cargo автора](https://github.com/rust-adventure/yt-low-poly-terrain-bevy/blob/300957d56b172d26709036f109ea99bc15bbb547/Cargo.toml) ·
[Асинхронная генерация и publish](https://github.com/rust-adventure/yt-low-poly-terrain-bevy/blob/300957d56b172d26709036f109ea99bc15bbb547/src/main.rs#L303-L424) ·
[Mundus terrain request](../../../crates/mundus-viewer/src/terrain.rs)

В актуальном Bevy `Commands` накапливает изменения в локальной очереди.
Параллельное планирование системы не делает асинхронным применение её
команд. Применение получает эксклюзивный доступ к `World`. У
`spawn_batch` есть общий путь для однотипных bundles; это сокращает
служебную работу, но не разбивает batch автоматически по времени.
`.chain()` в Mundus проводит зависимые системы через необходимые
точки deferred sync. Для измерения нужно отделять сбор команд, их
playback, propagation и Extract/Prepare. Быстрый worker не устраняет
длинный хвост на любой из этих стадий.
[Commands 0.20.1](https://docs.rs/bevy/0.20.1/bevy/ecs/system/struct.Commands.html) ·
[Schedule chain](https://docs.rs/bevy/0.20.1/bevy/ecs/schedule/trait.IntoScheduleConfigs.html#method.chain) ·
[Расписание Mundus](../../../crates/mundus-viewer/src/main.rs#L557)

Проверка `cargo tree --offline --locked -p mundus-viewer -e features`
дала штатный 3D-граф Bevy 0.20.1. Meshlet, Solari, Avian и Bevy Rapier
в нём не включены. Изменение renderer visibility и выбор физики
потребуют собственных сценариев с фактическим покрытием и памятью.

## Что переносимо из проектов

| Проект и проверенная версия | Наблюдение и соответствие Mundus |
| --- | --- |
| Bevytiles `483ed4d`, 0.2.1, Bevy 0.20, MIT/Apache-2.0 | Фактический источник — XYZ imagery, Terrarium heights и normals. `desired_tiles` строит quadtree по дистанции и горизонту. `covered` позволяет сохранить видимый старый тайл до присутствия в ECS родителя, четырёх детей, дедушки или 16 внуков. Для снятия берётся один снимок resident set, проверка замены применяется к видимым тайлам выше базового уровня. Тут нет гарантии подтверждённого на GPU неперекрывающегося покрытия. Native workers ограничены по числу, а каналы и очередь готовых payloads не имеют ёмкости. Копировать фиксированное число promotions на кадр не требуется. Для Mundus полезна идея замены небольшой части дерева, сохраняя текущий render-confirmed cut, стык и единственного владельца покрытия. Протокол проекта — XYZ. [Селектор](https://github.com/ziv/bevytiles/blob/483ed4daea55089720abec31f178c9394a6837f7/src/lod.rs#L53-L118) · [Владение тайлами](https://github.com/ziv/bevytiles/blob/483ed4daea55089720abec31f178c9394a6837f7/src/store.rs#L133-L265) · [Фоновая загрузка](https://github.com/ziv/bevytiles/blob/483ed4daea55089720abec31f178c9394a6837f7/src/source/native.rs#L60-L126) |
| Tantan, `binary_greedy_mesher_demo` `c205532`, Bevy 0.13, MIT/Apache-2.0 | Очереди генерации вокселей и мешинга разделены. Ближние задачи получают приоритет. Соседи доступны через `ChunksRefs`, грани получают bit masks, затем объединяются. Это пример разделения работы и передачи halo для объёмных данных. Для текущего heightfield полезна граница prepare/publish и работа с соседями. Greedy meshing не заменяет coarse/fine и stitch masks. Ограничения 64/32 описывают outstanding работы демо. Просмотрен и более новый авторский материал о RLE/upsampling. Его результаты относятся к другой реализации. [Lifecycle](https://github.com/TanTanDev/binary_greedy_mesher_demo/blob/c2055321b99f5f17096bab606e3fef755ac3a392/src/voxel_engine.rs) · [Mesher](https://github.com/TanTanDev/binary_greedy_mesher_demo/blob/c2055321b99f5f17096bab606e3fef755ac3a392/src/greedy_mesher_optimized.rs) · [Авторское видео](https://www.youtube.com/watch?v=ru_oz09Zo-s) |
| Veloren `6c99b29`, GPL-3.0-or-later, Specs | Клиент запрашивает ближние кольца первыми и отдельно получает грубые LOD zones. Раздельные границы retain/unload создают запас. Сервер валидирует запрос, переиспользует cached chunk, объединяет повторные задачи, кооперативно отменяет устаревшие и позже сериализует. Результат привязан к координате. При отмене и немедленном перезапросе полезно сохранить generation Mundus. Реализация сетевого мира служит источником политики спроса, timeout и отмены. [Клиент](https://gitlab.com/veloren/veloren/-/blob/6c99b292e0c3cbb5ab9c76e2c2f83a3ce73b295c/client/src/lib.rs#L2429) · [Сервер](https://gitlab.com/veloren/veloren/-/blob/6c99b292e0c3cbb5ab9c76e2c2f83a3ce73b295c/server/src/sys/msg/terrain.rs#L60) · [Job lifecycle](https://gitlab.com/veloren/veloren/-/blob/6c99b292e0c3cbb5ab9c76e2c2f83a3ce73b295c/server/src/chunk_generator.rs#L43) |
| Exofactory, материалы автора за 2025–2026 | Подтверждены texture/asset streaming и выбор terrain, mesh, texture и foliage LOD для нескольких камер. В ноябре 2026 автор описывает Bevy 0.20 и конечную область новой демоверсии. История про backpressure на конвейерах относится к симуляции, причём её топология позже изменилась. Публичный исходник загрузчика и гарантию покрытия из этих записей установить не удалось. Для Mundus это аргумент проверить два независимых viewport demand с общим владельцем residency. [Terrain](https://exofactory.net/blog/2025-07-06/) · [Несколько камер](https://exofactory.net/blog/2025-08-07/) · [Конвейеры](https://exofactory.net/blog/2025-09-08/) · [Ноябрьское обновление](https://exofactory.net/blog/2026-11-06/) |
| Sunny Shores | Автор публикует Bevy-тег, сетевую игру, бесконечный voxel world и alpha 0.21.0. Публичных исходников, лицензии исходников и подтверждения конкретного пула или greedy meshing не нашли. Для алгоритма используем проверяемый код Tantan. [Страница автора](https://mungbungo.itch.io/sunny-shores) · [Steam](https://store.steampowered.com/app/3789870/Sunny_Shores/) |
| Tiny Glade | Pounce Light подтверждает Bevy ECS, scheduling и другие части Bevy, а также собственный renderer. В Steam указан Vulkan 1.2. Выпущенный конструктор диорам подтверждает применимость ECS, но из открытых материалов нельзя извлечь open-world streaming contract. [Стек разработчика](https://pouncelight.games/tiny-glade/info/) · [Доклад о рендере](https://www.youtube.com/watch?v=jusWW2pPnA0) |
| `bevy_awesome_prod` `4012a30`, Unlicense | Список помогает находить проекты. Exofactory и Sunny Shores находятся в разделе Promising. Каталог не содержит их реализаций и не доказывает тезис о состоянии всех AA/AAA-проектов. [Pinned README](https://github.com/ThierryBerger/bevy_awesome_prod/blob/4012a300db85b538c9fbc2ba774ad63b88705002/README.md) |

Локальные ignored checkouts с проверенным remote и чистой ревизией
собраны в `examples/big_space`, `examples/bevytiles`,
`examples/binary_greedy_mesher_demo`, `examples/veloren` и
`examples/bevy_awesome_prod`. Veloren сохранён со sparse checkout.
Исходники сторонних игровых проектов в runtime не переносились.

## Координаты и `big_space`

Крейт хранит целочисленную координату ячейки выбранной разрядности и
локальный `Transform` с `f32`. Floating origin пересчитывает глобальные
трансформы относительно выделенного origin внутри иерархии. Partition
plugin индексирует занятые соседние ячейки. Issue #35 остаётся открытым
запросом к World Partition с подгрузкой и impostors. Слой VFS, cook,
приоритеты, подтверждение на GPU и эвикцию из этой заявки крейт не
предоставляет.
[Репозиторий](https://github.com/aevyrie/big_space) ·
[Partition](https://github.com/aevyrie/big_space/blob/1cdf1ad0a32ec1295181e7b5d25b38695ea84135/src/partition/mod.rs#L16) ·
[Issue #35](https://github.com/aevyrie/big_space/issues/35)

Upstream default `1cdf1ad` содержит 0.13.0 для Bevy 0.19. Опубликованный
`0.14.0-rc.0` совпадает с head draft PR #83 `d93dfe5`, MIT/Apache-2.0.
Изолированная программа с lockfile разрешила Bevy 0.20.1, собрала и
проверила две независимые иерархии в одном ECS. На ±1 млрд м входные
локальные смещения 1 и 10 мм измерились как 1,000047 и 9,999990 мм.
Ни viewer patches, ни GPU этой проверкой не задействованы.
[Crates.io](https://crates.io/crates/big_space/0.14.0-rc.0) ·
[PR #83](https://github.com/aevyrie/big_space/pull/83) ·
[Воспроизводимый probe](../../../artifacts/bevy-streaming-audit/big-space-compat/src/main.rs)

На текущем Coastal высотное поле занимает 0–10 240 м, ocean bounds
расширяют комнату до −30 000…40 240 м. 19,584 км — путь туда и обратно,
а не координата самого дальнего объекта. Измеренный шаг представимых
`f32` на оси составляет 0,977 мм при 10,24 км, 3,906 мм при 40,24 км и
7,812 мм при 100 км. Хранение двух абсолютных поз на 40,24 км уничтожает
примерное смещение +1 мм ещё до вычитания камеры. При вычитании на
широких координатах перед первой конвертацией дистанция сохранилась.
Эти числа проверяют арифметику. Видимое дрожание и предел редактора на
этой сцене ещё не измерены. Практический масштаб определяется самой малой
значимой деталью и локальными ошибками проекции, а не универсальной
границей 5–10 км.
[Размеры fixture](../../../crates/mundus-world/examples/coastal_highlands.rs#L24) ·
[Pose](../../../crates/mundus-world/src/portal.rs#L9) ·
[Terrain axis](../../../crates/mundus-world/src/terrain.rs#L235)

Каноническая координата должна сохранять отдельный `space` и
широкую позицию либо ячейку с локальным смещением до вычисления
view-relative данных. Сейчас `Pose`, bounds, высоты и мировые вершины
page, BVH и записи размещения содержат room-local `f32`. В renderer
portal RTT использует позу, перенесённую в другую комнату, а поверхности
и свет разделены по render layers. Формат отклоняет портал с одинаковым
`space` обоих концов. Поэтому один независимый render origin на активную
комнату — возможный эксперимент. Два далёких вида **одной** комнаты
потребуют per-view трансформов или прокси поверх единого владения ресурсом.
Upstream split-screen продублировал иерархию для этого случая.
[Валидация порталов](../../../crates/mundus-world/src/records.rs#L259) ·
[Системы камер](../../../crates/mundus-viewer/src/render.rs#L351) ·
[FloatingOrigin](https://github.com/aevyrie/big_space/blob/d93dfe597add5f002d1904c1c408b2d09677070c/src/floating_origins.rs#L15) ·
[Split-screen](https://github.com/aevyrie/big_space/blob/d93dfe597add5f002d1904c1c408b2d09677070c/examples/split_screen.rs)

Разбиение для static batches в Mundus выбирает индексы, а affine poses
по-прежнему содержат перевод в комнату. Fork PBR сравнивает source
группы, включающий `GlobalTransform`, и при изменении компонирует его
с каждым instance pose. Сдвиг всех корней может поэтому инвалидировать
переиспользуемые instance buffers без видимого изменения контента.
Переход между origin cells должен проверить upload bytes, а не только
позицию камеры. Проверить также terrain/grass/water, phase волн,
skinned pose, каскады, portal clip, culling, кадр происхождения
асинхронного depth pick и согласованное сохранение через editor/cook.
Решение о runtime-подключении после fixture с известными малыми смещениями
и переносом на целевой масштаб. Размер клетки streaming и размер
координатной клетки могут различаться.
[Форма групп](../../../crates/mundus-viewer/src/stream/batches.rs#L99) ·
[Кэш instance upload](../../../vendor/bevy_pbr/src/render/mesh/static_instances.rs#L350) ·
[Вода](../../../crates/mundus-viewer/src/environment.rs#L110) ·
[Editor pick](../../../crates/mundus-viewer/src/editor/viewport_pick.rs#L385)

## Реальная цепочка Mundus

| Стадия | Кто владеет данными и что проверяется |
| --- | --- |
| Идентификация | Space, авторские placement identities и VFS key живут отдельно от ECS и render handles. В pack и loose работают одни логические ключи. Terrain, mip и mesh tier имеют отдельные payload keys или ranges. Сама сцена содержит один массив placements. [World records](../../../crates/mundus-world/src/records.rs#L58) · [VFS range](../../../crates/mundus-vfs/src/lib.rs#L262) |
| Спрос | `portal::advance` определяет пространство и обязательное near coverage. `stream_spaces` решает, какая комната нужна. `PlacementDemand` собирает projected demand main/portal, а texture и geometry используют его. Overview terrain и terrain core следят за своим набором tile owners. [Расписание](../../../crates/mundus-viewer/src/main.rs#L557) · [Demand main/portal](../../../crates/mundus-viewer/src/stream/demand.rs#L141) |
| Подготовка | Room и часть terrain/mesh/texture jobs используют `IoTaskPool` и неблокирующий poll. Комнатный job объединяет read, decode, validation, подготовку пространственного индекса и план batches. Геометрия и текстуры удерживают reservation до результата и отбрасывают неактуальное. CPU decode в I/O job может влиять на ожидание других задач. Влияние на очередь отдельно не измерено. [Room job](../../../crates/mundus-viewer/src/stream.rs#L1724) · [Mesh worker](../../../crates/mundus-viewer/src/geometry.rs#L931) · [Texture worker](../../../crates/mundus-viewer/src/texture.rs#L544) |
| Публикация и снятие | Для cooked terrain работа связана с root/revision, generation и подтверждением render resources. Near pages и дальний cut сохраняют покрытие в переходе. Комната публикуется большими ECS-порциями. Выгрузка снимает room и skin roots с потомками. Weak caches в `Stream` помогают не продлевать владение материалами. Копия в Render может пережить Main-World handle, поэтому GPU release учитывается отдельным подтверждением. [Room retire](../../../crates/mundus-viewer/src/stream.rs#L648) · [Interning](../../../crates/mundus-viewer/src/stream.rs#L1862) · [Покрытие](../../../crates/mundus-viewer/src/terrain/cover.rs#L14) · [Cut publish](../../../crates/mundus-viewer/src/terrain/overview.rs#L585) |

`gpu_ready` в terrain trace фиксирует наличие ожидаемых ресурсов в
render world. Физическая передача и показ измеряются отдельно.
В A1/P1/P2/A2 ожидания движения 46/2/3/57, а в штатном профиле осталось
одно ожидание 85,73 мс между `uploaded` и подтверждением. В TA1
проверились 3489 сквозных frame IDs без пропусков Game/Render/GPU.
CPU marks разделены с GPU clocks.
[Контроль покрытия](TERRAIN_HOLD_EVIDENCE.md) ·
[Timeline verifier](../../../tools/verify_frame_timeline.py)

## Приоритеты, доказательства и условия исправления

### 1. Изменение mesh LOD переписывает неизменившиеся инстансы

На первом кадре обратного пути во всех шести сохранённых прогонах
`89a6dfd` зарегистрированы **17 792 bind** для draw groups и
**384 486 инстансов**. `static_model_uploads.csv` даёт 67 669 536 байт
(64,53 МиБ) за 208 вызовов записи. Все байты атрибутированы
`mesh_source_bytes`. `material_source_bytes = 0`. В TA1
`valley-oak-crown` и `valley-oak-trunk` каждый сменили LOD2→0 у
2568 групп с 87 444 инстансами.

| Прогон | ID первого западного кадра | Game, мс | Static Prepare CPU, мс | GPU Render Graph, мс | Terrain Update, мс |
| --- | ---: | ---: | ---: | ---: | ---: |
| A1 | 1935 | 22,423 | 64,133 | 103,926 | 0,021 |
| P1 | 1976 | 22,798 | 51,724 | 101,605 | 0,032 |
| P2 | 1962 | 21,944 | 61,199 | 103,537 | 0,024 |
| A2 | 1923 | 22,569 | 63,608 | 102,758 | 0,011 |
| TA1 | 1924 | 34,014 | 63,155 | 102,969 | 0,027 |
| M1 | 1919 | 34,365 | 62,901 | 104,343 | 0,023 |

Кадры движения приняты. Стадии могут перекрываться, их времена не
складываются. Вклад upload во время GPU-графа потребует отдельного
замера. Воспроизведение идёт по первому `leg=2` в `flight.csv` с
нумерацией от 1. Считаем `bind` по `frame` в `mesh-draw-lods.csv`
и связываем с `flight_row` в `static_model_uploads.csv`,
`frame_timeline.csv` и `gpu_frame_timing.csv`.
[Независимый replay](../../../artifacts/bevy-streaming-audit/turn-replay.json) ·
[Сырые прогоны](../../../artifacts/coastal-highlands/performance-ab/89a6dfd5e48ce52c1feb57753a7c2a82e3a56a98)

Geometry time budget ограничивает планирование новых загрузок. Цикл
перепривязки уже доступного LOD находится вне этого бюджета. В fork PBR
изменение mesh source инвалидирует подготовленную группу. При повторной
упаковке каждая запись `MeshUniform` содержит и позу, и зависящий от
уровня `first_vertex` и mesh metadata. Порог 1 МиБ применяется к одному
объединённому write, поэтому суммарные байты кадра растут с числом групп.
Смена texture tier и ранний terrain attach здесь не определяют объём
записей.
[Перепривязка draw](../../../crates/mundus-viewer/src/stream.rs#L792) ·
[Бюджет планирования](../../../crates/mundus-viewer/src/geometry.rs#L1124) ·
[Инвалидация и размещение](../../../vendor/bevy_pbr/src/render/mesh/static_instances.rs#L350) ·
[Группировка записей](../../../vendor/bevy_pbr/src/render/mesh/static_instances.rs#L502)

Первый кандидат разделяет неизменяемые instance rows и метаданные
выбранной geometry tier. Меняем небольшую привязку выбранного меша,
сохраняя позиции и диапазоны. Если GPU preprocessing требует
иного представления первых вершин, сперва проверяем контракт direct,
indirect и shadow paths на одном наборе. Для смены, которую нельзя
сделать атомарным дёшевым обновлением, сохраняем прежний готовый LOD до
публикации нового и измеряем фактическое время apply/prepare. Приёмка
сравнивает разворот и прямой пролёт, требует исключить массовую запись
неизменившихся поз, сохранить picking и силуэты теней, подтвердить
лимиты памяти и показ по тем же позициям.

### 2. Индекс по размещениям строится после чтения всей комнаты

Grounded pack и loose содержат один совпадающий
`world/coastal-highlands/scene.json` в **75 397 161 байт** с 484 108
размещениями. В рабочем `active.idx` 59 785 записей. Чтение каталога
и чтение payload сцены нужно измерять отдельными стадиями, поскольку
разбиение сцены может изменить число записей. TA1 подгружает и
валидирует сцену целиком, готовит индекс,
устанавливает 31 647 draw entities, из них 24 697 групп. При подготовке
вида `NoFrustumCulling` временно назначается всем draw комнаты. Ready
проверяет mesh, pipeline/material и количество инстансов, после чего
снимает этот флаг.

| Свидетельство TA1 | Измерение |
| --- | ---: |
| Worker decode / prepare / план batches | 319,36 / 236,72 / 179,4 мс |
| Максимум room system / отдельного deferred playback / room acknowledgement | 117,16 / 19,30 / 17,42 мс |
| Request → publish / publish → room GPU-ready по логу | 0,983 / 2,144 с |

Максимумы Tracy относятся к отдельным областям. Для утверждения об их
совпадении нужны ID кадров. Полёт отдельно читает сцену при построении
маршрута до инициализации viewer. Сравнение cold startup обычного
`--pack` должно исключить этот служебный read.
[Чтение JSON](../../../crates/mundus-viewer/src/stream.rs#L1759) ·
[Room publication](../../../crates/mundus-viewer/src/stream.rs#L1355) ·
[Прогрев вида](../../../crates/mundus-viewer/src/stream.rs#L595) ·
[Render acknowledgement](../../../crates/mundus-viewer/src/stream.rs#L1155) ·
[Подготовка маршрута](../../../crates/mundus-viewer/src/route/terrain_flight.rs#L383) ·
[TA1 Tracy](../../../artifacts/coastal-highlands/performance-ab/89a6dfd5e48ce52c1feb57753a7c2a82e3a56a98/TA1/tracy-cpu-aggregate.csv)

Кандидат — маленький room header и cooked пространственные pages для
placements через существующий pack/loose VFS. Заголовок перечисляет
стабильные идентификаторы зависимостей и границы, worker декодирует
только нужные pages. Room root остаётся владельцем пространства и
порталов. Публикуется готовый near/portal cut, а остальное вводится и
снимается постепенно. Начать на одном экстерьере. При неизменном
видимом наборе увеличивать число далёких объектов. Проверить, что
объём стартового чтения и фактическое время Game apply/Render prepare
определяются рабочей областью. Проверить полноту coverage, shadow и
skin admission, возврат и stale generation. Общий writer редактора
сохраняет стабильные IDs и sparse override.

### 3. Запрос портала и снятие используют один порог

Текущий радиус 7 м участвует и во входе, и в отмене. При колебании
на 6,99/7,01 м перед открытым `courtyard-observatory` с видом на
проём код может запросить, снять и снова запросить ресурс. Отменённый
room job занимает общий слот до завершения. Read, decode и prepare в
нём не прерываются на границе стадий. Coastal не содержит порталов.
Здесь установлен риск по коду. Terrain уже держит core и более
широкий retain window.
[Порог portal demand](../../../crates/mundus-viewer/src/portal.rs#L70) ·
[Cancel/retirement](../../../crates/mundus-viewer/src/stream.rs#L1219) ·
[Слот admission](../../../crates/mundus-viewer/src/stream.rs#L1645) ·
[Окна terrain](../../../crates/mundus-viewer/src/terrain.rs#L324)

Проверить переход и возврат, открытие и закрытие, jitter у порога и
замену цели другим порталом до завершения job. Записывать queue age,
discarded bytes, decode/prepare time, освобождение и срок готовности
каждого request generation. Исследовать разделение enter/retain и
кооперативный abandon на безопасных стадиях, если подтвердится churn.
Main остаётся приоритетом, портал сохраняет отдельное demand.

### 4. Одна правка размещения проходит по всей authoring комнате

Sparse journal хранит редакторскую правку, но Game копирует список
placements. Worker строит `PreparedPlacements` заново. Authoring
publish обновляет Transform и identity для каждого прямого draw,
сохраняя root. Terrain-brush уже использует отдельные dirty snapshots
и переиспользует неизменившиеся owners. Измерить одну правку на
5 тыс. и 200 тыс. размещений с одинаковой видимой областью. Разделить
clone, индекс, ECS apply и Render. При оптимизации сохранить picking,
явный revision и те же save/undo/redo, reopen и cook. Это установленная
зависимость объёма работы от сцены, без свежего замера времени редактора.
[Clone](../../../crates/mundus-viewer/src/stream.rs#L1677) ·
[Authoring apply](../../../crates/mundus-viewer/src/stream/authoring.rs#L49) ·
[Sparse store](../../../crates/mundus-world/src/authoring.rs#L703) ·
[Terrain edits](../../../crates/mundus-viewer/src/terrain/edit.rs#L126)

Приоритет у перепривязки LOD и room admission с фактической стоимостью
публикации. Следующий замер отдельно показывает очереди I/O/compute,
завершение устаревших работ, Commands apply, Render Prepare и
PresentMon. Whole-cut turnover и texture churn уже имеют разбор
повторных read и release. Локальный кэш стоит проверять с реальным
выигрышем на развороте и с учётом удержанных байтов. Для этого аудита
использованы сохранённые GPU записи и новая headless проба.
[Предыдущее исследование reuse](TERRAIN_HOLD_EVIDENCE.md#цена-повторного-использования-на-полёте-g1)
