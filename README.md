# Mundus Engine

Основа Rust-движка на Bevy с общими records, VFS, cooker и редактором.
В репозитории есть авторская карта Portal Lab из двух пространств.
Статус проекта и доказательства проверок находятся в [журнале цели](docs/goals/tamriel/STATE.md).

## Сборка

Запускайте из корня проекта. Версия Rust зафиксирована в
`rust-toolchain.toml`. Графический запуск требует рабочий адаптер для wgpu.

```powershell
cargo build --locked --workspace
cargo test --locked --workspace
```

## Настройки viewer

Укажите `--config PATH`, чтобы запускать viewer с одним пресетом окна и
streaming. [Пример JSON](config/viewer.json) содержит бюджеты текстур,
мешей и terrain в байтах, размер окна, режим показа, имитацию задержки
чтения и переключатель Tracy. Можно сохранить только меняемые поля.
Соответствующие аргументы CLI имеют приоритет независимо от порядка.
Без файла остаются встроенные значения. Несуществующий файл, неизвестный
ключ или значение неправильного типа останавливают запуск до открытия мира.

```powershell
cargo run --locked -p mundus-viewer -- --config config/viewer.json --pack local-data/portal-lab
```

`texture_read_ahead` разрешает читать следующий диапазон mip, пока GPU
готовит предыдущую текстуру. По умолчанию параметр включён.
Одновременно есть максимум одно чтение и
одна GPU-подготовка. Оба резерва входят в `texture.gpu_bytes`, размер
ожидающего диапазона ограничен `texture.read_bytes`. Значение `false`
возвращает последовательную обработку для сравнительных запусков.

[Сравнение pack и cooked loose](docs/goals/tamriel/PACK_LOOSE_RUNTIME_EVIDENCE.md)
содержит замеры старта, движения у горизонта, памяти и чтения диапазонов
на одном корпусе с 200 000 размещений.

`mesh_schedule_budget_us` задаёт общее время CPU на переключение уже
подготовленных уровней детализации мешей в одном Update. По умолчанию
это 1000 мкс. Одно переключение завершается целиком. Остальные ждут
следующего кадра, если бюджет исчерпан. Поиск кандидатов, опрос чтения
и подтверждение GPU выполняются отдельно.

Для объединения повторяемых непрозрачных mesh placements в cooked мире
задайте верхнеуровневый ключ `static_mesh_batch_gpu_bytes` в JSON.
Бюджет отдельный от `mesh.gpu_bytes` и измеряется в байтах.
Значение по умолчанию 0. На маршруте с 200 тысячами размещений измерен
пресет 67108864. Одиночные размещения, группы за пределами бюджета и
authoring используют обычные draws. Если GPU не поддерживает требуемые
storage buffers, применяется тот же маршрут.
Верхнеуровневый ключ `static_mesh_batch_cell_meters` задаёт размер ячейки
группировки положительным целым числом метров. По умолчанию 128.
Крупные ячейки могут уменьшить число draws. Более широкие границы групп
снижают точность отсечения по пирамиде видимости.

Для скелетных мешей `skin.pose_bytes` задаёт общий логический бюджет
текущих и предыдущих палитр для размещений во всех прогреваемых и
активных пространствах. Число костей каждого экземпляра округляется
вверх до кратного четырём, один элемент каждой палитры занимает 64 байта.
Значение по умолчанию 32 МиБ. `skin.install_budget_us` задаёт время установки
скелетов за обновление в микросекундах (по умолчанию 1000, минимум 1).
Движок измеряет создание иерархии и постановку команд в очередь для
каждого экземпляра. Начатый скелет устанавливается целиком, поэтому
последний экземпляр может выйти за пределы бюджета.
Выгрузка освобождает резерв после удаления регистраций в render world.
В событии `skin_gpu_ready` указываются резерв комнаты, фактическая
длина staging в байтах и размеры двух общих GPU-буферов Bevy. Эти
буферы могут сохранить достигнутую ёмкость после выгрузки комнаты.

## Профилирование

Для анализа streaming соберите viewer с feature `tracy`. Включение в
файле `"profiling": { "tracy": true }` и флаг `--tracy` равнозначны.
Для обычного запуска переключатель можно опустить. Сборщик подключается
по `127.0.0.1`. Запустите его в отдельном терминале до запуска viewer.
Версия инструмента должна совпадать с Tracy, встроенным в сборку Rust.
Для зависимостей в текущем `Cargo.lock` используется 0.14.1.
[Руководство Bevy](https://github.com/bevyengine/bevy/blob/v0.20.1/docs/profiling.md) · [Сборки Tracy](https://github.com/wolfpld/tracy/releases/tag/v0.14.1)

```powershell
tracy-capture -a 127.0.0.1 -o artifacts/streaming.tracy -s 15
cargo run --release --locked -p mundus-viewer --features tracy -- --config config/viewer.json --tracy --pack local-data/portal-lab
tracy-csvexport -f streaming. artifacts/streaming.tracy
```

Зоны `streaming.update.*` показывают работу стадий streaming на
пути кадра. `streaming.ack.*` измеряют CPU проверок GPU-готовности в
render world, `streaming.worker.*` показывают чтение и декодирование
на фоновых потоках. При агрегации берите верхние зоны выбранной
стадии и учитывайте перекрытие потоков. Интервалы фактического показа
снимайте PresentMon. Для базового замера используйте обычную сборку.
[Метрики PresentMon](https://github.com/GameTechDev/PresentMon/blob/v2.6.0/README-ConsoleApplication.md)

## Alpha Lab

Alpha Lab содержит решётку с текстурной маской и две полупрозрачные
панели на разной глубине. Полосы на задней стене видны через отверстия
решётки и позволяют проверить смешивание в области перекрытия панелей.

```powershell
cargo run --release --locked -p mundus-cook -- data/alpha-lab local-data/alpha-lab-pack
cargo run --release --locked -p mundus-cook -- --loose data/alpha-lab local-data/alpha-lab-loose
cargo run --release --locked -p mundus-viewer -- --pack local-data/alpha-lab-pack
```

Поле `alpha` у базового объекта задаёт отсечение
`{"mode":"mask","cutoff":0.5}` или смешивание
`{"mode":"blend","opacity":0.55}`. По умолчанию материал непрозрачен.
Для проверки первого ракурса передайте `--capture-spawn` с новым путём
к PNG. Viewer завершится после записи кадра или по ошибке.

```powershell
New-Item -ItemType Directory -Force artifacts/alpha-lab
cargo run --release --locked -p mundus-viewer -- --pack local-data/alpha-lab-pack --resolution 960x600 --capture-spawn artifacts/alpha-lab/pack.png
cargo run --release --locked -p mundus-viewer -- --loose local-data/alpha-lab-loose --resolution 960x600 --capture-spawn artifacts/alpha-lab/loose.png
```

## Portal Lab

```powershell
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab
cargo run --locked -p mundus-viewer -- --pack local-data/portal-lab
```

Исходные текстуры Portal Lab находятся в `data/portal-lab-texture-sources/`.
Команда `mundus-cook texture INPUT.png OUTPUT.rgba8` преобразует sRGB PNG
в плотно упакованную цепочку mip. Запись текстуры в индексе V7 хранит
относительный ключ ресурса и размеры исходного уровня.

Записи пространств задают конечные поверхности воды, участки травы
и направленный свет. Трава использует высоту и материал terrain после
применения правок редактора. Индекс V7 хранит базовые объекты и диапазоны
LOD мешей. Размещения ссылаются на базовые объекты по ID.

Количество травинок на fine-странице определяется площадью и плотностью
участков травы. Сначала резервируются поверхность и её объёмные пучки.
Оставшийся бюджет `terrain.gpu_bytes` и предел буфера адаптера определяют,
сколько кандидатов можно проверить до фильтрации по материалу. На кандидата
резервируется 72 байта или 96 байт при плавном исчезновении травинок.
Когда хватает памяти только на поверхность, она отображается без отдельных
травинок. Полная детализация заменяет её после подтверждения загрузки,
если обе версии одновременно помещаются в бюджет.

`terrain_detail_radius_meters` задаёт горизонтальное расстояние от камеры
до ближайшей точки страницы для загрузки fine-уровня. По умолчанию это
6,5 м, допустимый диапазон — от 0 до 1024 м. Для крупных миров отбор
ограничен окном 5×5 страниц и бюджетом terrain.

Необязательный объект `terrain_grass` добавляет фактуру пучков к поверхности
грунта с учётом цвета, плотности и фильтров материалов заданных участков
травы. `strength` задаёт силу эффекта от 0 до 1 (по умолчанию 0.8). При
`patch_size_meters`, равном 96 м, два слоя фактуры повторяются через 48 м и
8 м. Fine, coarse и обзорные тайлы используют одни координаты пространства.
Mipmap-фильтрация сглаживает фактуру вдали.
Редкие объёмные пучки дополняют фактуру на coarse-страницах и обзорных
уровнях до 3 включительно. До 256 кандидатов на тайл резервируются вместе
с его мешем. Отдельные травинки рисуются на fine-страницах.
Пара `terrain_grass.blade_fade_meters` задаёт начало и конец прореживания
травинок по горизонтальному расстоянию от камеры. Верхняя граница
ограничена радиусом Fine. Тайл Fine сохраняет те же пучки, а координаты
основания травинок добавляют 24 байта на кандидата к резерву страницы.

При `terrain_grass.compact_tufts = true` средний слой использует восемь
треугольных травинок на корень и общий набор мешей. На прибрежной странице
64 × 64 м шаг корней равен 1 м до отбора по плотности и материалу. На каждом
следующем обзорном уровне шаг удваивается. Цвет, ширина и диапазон высот
берутся из участка травы. Хранилище тайла занимает 32 байта на принятый
корень (до 4096 корней) плюс uniform-буферы материала для непустого тайла.
Общие меши занимают 7 863 360 байт бюджета terrain один раз за запуск.
Пресет `viewer-coastal-continental.json` включает этот слой.

Cook создаёт отдельные coarse и fine terrain pages из общей сетки
редактора. Для проверки того же cooked snapshot через loose VFS
выберите свежую папку назначения.

```powershell
cargo run --locked -p mundus-cook -- --loose data/portal-lab local-data/portal-lab-cooked-loose
cargo run --locked -p mundus-viewer -- --loose local-data/portal-lab-cooked-loose
```

Исходники двух мешей Portal Lab находятся в `data/portal-lab-mesh-sources/`.
Команда `mundus-cook mesh` публикует `mesh.json` и `payload/<VFS-key>`
в новую папку. Запись `mesh.json` добавляется в `meshes` индекса,
а payload монтируется по тому же ключу через loose или pack.

```powershell
cargo run --locked --release -p mundus-cook -- mesh data/portal-lab-mesh-sources/sculpture.json local-data/sculpture-build
```

Автоматический маршрут сохраняет PNG, состояния и интервалы кадров
в `frames.csv`, render spans в `render.csv` и события резидентности в
`textures.csv` и `meshes.csv`. `mesh-route.csv` связывает выбранные
размещения Portal Lab с их GPU-представлением. Каталог результата
выбирается отдельно для каждого запуска. Лимиты мешей задают
`--mesh-gpu-bytes` и `--mesh-read-bytes`. Страницы terrain записывают
`terrain.csv` и `terrain-route.csv`. Их лимиты задают
`--terrain-gpu-bytes` и `--terrain-read-bytes`.
World V6 добавляет адресуемые узлы дальнего рельефа для больших
пространств. Viewer сохраняет прежний полный срез до подтверждения
всех страниц следующего среза. Границы соседних LOD совпадают по
сегментам и высотам. Для запуска используйте авторские записи V7
и заново выполните cook. Viewer и cooker отклоняют записи V6.

Дальний рельеф получает независимые лимиты `terrain_overview.gpu_bytes`
и `terrain_overview.read_bytes` в JSON-конфигурации (по умолчанию 8 МиБ
и 1 МиБ). Флаги `--terrain-overview-gpu-bytes` и
`--terrain-overview-read-bytes` переопределяют эти значения. Нулевой
GPU-бюджет отключает дальний рельеф. Положительный параметр
`terrain_overview_stall_timeout_ms` (200 мс по умолчанию) ограничивает
ожидание прогресса отложенного покрытия при непрерывном движении.
Продвижение отсчитывается по монотонным часам.

`terrain_residency_budget_us` задаёт положительный общий бюджет времени
на проверку и понижение или снятие резидентных страниц за один Update
(1000 мкс по умолчанию). Проверка продолжается с сохранённой позиции.
Обязательное Coarse получает приоритет при освобождении места, а GPU
расход учитывается до подтверждения освобождения из Render.

В `terrain_overview.csv` события
`publish` и `ownership` содержат подтверждённый срез и координаты
видимых ближних страниц и дальних узлов.
Если VFS завершил чтение ошибкой до возврата счётчика I/O, событие
`read_unmeasured` оставляет `payload_bytes_read` пустым. Работа получает
верхнюю границу чтения до запуска.

```powershell
cargo run --locked -p mundus-viewer -- --pack local-data/portal-lab --route artifacts/portal-lab --load-delay-ms 60
```

Для редактирования откройте авторские записи и отдельный слой правок.
Правая кнопка мыши управляет обзором, WASD перемещает камеру, Q/E меняют
высоту, Shift ускоряет. O закрывает или открывает связь во время проверки.
Alt+левый клик выбирает ближайшее пересечение с границей размещения
в активной комнате и открывает ту же запись в инспекторе размещений.

```powershell
cargo run --locked -p mundus-viewer -- --loose data/portal-lab --editor local-data/portal-lab-edits
```

При работе кистью прежнее покрытие остаётся видимым до подготовки всей
группы изменённых страниц. Редактор показывает состояние обновления
terrain и ожидание бюджета. Save записывает каноническое состояние слоя
сразу, включая правку, ожидающую публикации в viewport.

`terrain_edit_capture_budget_us` задаёт положительный бюджет времени CPU
на подготовку снимков для всех комнат за один Update (по умолчанию
1000 мкс). Снимок готовится целиком и может превысить бюджет, после
чего оставшиеся снимки переходят на следующий кадр. При наличии снимков
маршрут пишет `terrain_live_capture.csv` с общим временем, количеством
снимков и превышением бюджета за Update.

Скриптовый GPU-маршрут live edit использует авторский Portal Lab и тот же
путь brush/undo/redo/save. Укажите свежие каталоги слоя и доказательств.

```powershell
cargo run --locked -p mundus-viewer -- --loose data/portal-lab --editor local-data/portal-lab-live-edit --terrain-edit-route artifacts/portal-lab-live-edit
```

После сохранения повторный cook включает слой редактора в pack.
Cooker проверяет входные данные и переиспользует готовые продукты
неизменившихся пространств. Вывод показывает `built` и `reused`.

```powershell
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab local-data/portal-lab-edits
cargo run --locked -p mundus-viewer -- --pack local-data/portal-lab
```

## Потоковое покрытие terrain

В больших пространствах viewer удерживает coarse вокруг текущей камеры
и подгружает соседние страницы. Следующий шаг ждёт подтверждённого
покрытия. При давлении на бюджет обязательные страницы вытесняют дальние
страницы и fine. Редактор атомарно публикует исходную coarse-сетку
комнаты при открытии. Правка заменяет только группу затронутых страниц.

Для повторяемого GPU-пролёта по авторскому корпусу 1025×1025 используйте
свежие папки. Опция `--resolution` задаёт физический размер окна.

```powershell
cargo run --locked --release -p mundus-world --example terrain_corpus -- local-data/terrain-corpus 1025 1025
cargo run --locked --release -p mundus-cook -- local-data/terrain-corpus/source local-data/terrain-corpus/pack
cargo run --locked -p mundus-viewer -- --pack local-data/terrain-corpus/pack --terrain-flight-route artifacts/terrain-flight --resolution 3440x1440 --terrain-gpu-bytes 262144 --flight-laps 3
python tools/verify_terrain_flight.py artifacts/terrain-flight --laps 3 --resolution 3440x1440 --gpu-budget 262144 --minimum-seconds 300
```

Для вида вдоль горизонта добавьте `--flight-pitch 0` в viewer и
`--pitch 0` в валидатор. Без флагов сохраняется прежний вид вниз
примерно на 58°. `flight_setup.json` содержит угол и время
подготовки маршрута. `profiling.mesh_attachments` в JSON выбирает
`summary` для счётчиков привязок по группам или `placements` для
ID и поз каждого экземпляра. По умолчанию terrain flight использует
сводку, а Portal Lab пишет подробные записи.

Для маршрута `--terrain-flight-route` JSON-флаг `profiling.gpu_frame_timing`
(по умолчанию `false`) записывает `gpu_frame_timing.csv` и
`gpu_frame_timing_summary.json` рядом с `flight.csv` и добавляет
`frame_timeline.csv`. Поле `flight_row`
содержит номер строки данных маршрута, начиная с 1. Два GPU timestamp
охватывают команды RenderGraph между Begin и концом Render на одной очереди.
Копии загрузок, автоматически добавленные перед командами submit, отдельный
submit для screenshot/readback и показ изображения на мониторе лежат вне
измерения. Для строк `status=ok` длительность в миллисекундах равна
`(end_tick - begin_tick) * period_ns / 1e6`. Остальные статусы объясняют
пропущенные данные. Итог содержит число извлечённых и отправленных кадров,
пропуски очереди записи и состояние поддержки timestamps.

В `frame_timeline.csv` тот же `flight_row` связывает CPU-отметки со
строкой маршрута и результатом GPU. Отметки в наносекундах отсчитываются
от одного монотонного начала. `game_first_ns` записывается системой
`First`, `route_record_ns` соответствует отметке рекордера, а
`game_after_last_ns` ставится после расписания `Last`.
`extract_snapshot_ns` означает приём именно этого снимка игрового мира.
Интервал после `Last` до снимка может включать ожидание RenderApp,
служебную работу и часть Extract.

`render_before_extract_commands_ns` и `render_after_post_cleanup_ns`
обрамляют именованные наборы Render. Внутри них `graph_before_begin_ns`
и `graph_after_submit_set_ns` отмечают границы наборов RenderGraph.
Прохождение Submit само по себе не подтверждает выполнение GPU или
показ кадра. `gpu_request` описывает допуск запроса, а окончательный
статус timestamp находится в `gpu_frame_timing.csv`. Шкалы CPU и GPU
сравниваются по идентификатору строки, арифметика между шкалами
не определена. Пустые отметки сопровождаются `render_status`.
Последняя строка `summary` не имеет ID и содержит счётчики пропусков,
повторов Extract и переполнения ограниченной очереди записи.

В `static_model_uploads.csv` тот же `flight_row` связывает подготовку
страниц статических экземпляров с конкретным Render-кадром.
Файл содержит число вызовов записи в очередь, байты данных,
число экземпляров, причины повторной записи и CPU-время
подготовки. Счётчики байтов относятся к вызовам API.
Статус `prepare_unobserved` указывает на неполное наблюдение.

Для анализа сохранённого прогона запустите
`python -B tools/verify_frame_timeline.py <каталог-прогона>`.
Команда проверяет привязки и пропуски, публикует p50/p95/p99 для
CPU стадий и GPU очереди отдельно и показывает номера самых
долгих строк. Сводки полного прогона и движения считаются отдельно.

JSON-флаг `profiling.startup_coverage` (по умолчанию `false`)
добавляет проверку стартовой камеры к `--terrain-flight-route`.
`startup.png` по-прежнему фиксирует первый coarse вид. Маршрут
удерживает эту позу, пока для неё не подтверждены точный terrain cut,
требуемые LOD мешей и mip текстур в подготовленных материалах. После
проверки readback сохраняется `startup-target.png` и начинается полёт.
`startup_coverage.json` содержит время первого coarse и target этапов,
подтверждённый render frame и причину ограничения при неполном покрытии.
При сравнении запусков известное состояние файлового и shader cache
записывается отдельно.

## Упаковка файлов

`mundus-pack` публикует готовые файлы с каноническими логическими именами.
Для преобразования авторских records и применения правок используйте
`mundus-cook`.

```powershell
cargo run --locked -p mundus-vfs --bin mundus-pack -- pack data/portal-lab local-data/raw-example
cargo run --locked -p mundus-vfs --bin mundus-pack -- repack data/portal-lab local-data/raw-example
```

Контейнер, loose mounts и правила приоритета описаны в
[дизайне основы](docs/goals/tamriel/FOUNDATION.md).
