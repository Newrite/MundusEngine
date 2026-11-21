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

Для нативного DLAA на основной камере соберите viewer с `--features dlaa`
и укажите `"dlaa": true` в конфиге. Это режим DLAA в NVIDIA NGX Super
Resolution. При переходе через портал viewer сбрасывает его историю.
При создании контекста и изменении размера окна в журнале выводятся
фактические размеры рендера и вывода. Портальная камера использует
собственное изображение. По умолчанию DLAA выключен.

Нужны RTX, Vulkan, абсолютные пути `DLSS_SDK` (NVIDIA v310.9.1),
`VULKAN_SDK` (Vulkan headers) и libclang для bindgen. Поместите
`nvngx_dlss.dll` из `lib/Windows_x86_64/rel` SDK рядом с exe.
Для отдельного теста Solari с Ray Reconstruction также нужна
`nvngx_dlssd.dll` рядом с exe **примера**.
[Инструкции и условия поставки SDK](https://github.com/bevyengine/dlss_wgpu/tree/abcb93452dc548a6f0061e106d1f058511bb02b6#downloading-the-dlss-sdk).

```powershell
cargo build --locked -p mundus-viewer --features rtgi-reference --example rtgi-reference
.\target\debug\examples\rtgi-reference.exe artifacts\rtgi-native-reference
```

Тест создаёт новую папку и сохраняет три кадра 480×360. Перед снимком
он ожидает GPU timestamps Solari и Ray Reconstruction. Приёмник виден
камере, отражатель и источник доступны только трассировке. Источник
целиком за плоскостью лицевой стороны приёмника. Тест сравнивает
центральную область изображения с двумя отдельными запусками
(почти погашенный источник и удалённый отражатель). Код возврата
отражает результат всех проверок.

Объект `ray_irradiance` в конфиге viewer включает непрямой свет
от смонтированной геометрии.

```json
{
  "ray_irradiance": {
    "build_budget_us": 600,
    "gpu_budget_us": 300
  }
}
```

Эти значения задают время CPU-подготовки и целевое GPU-время очередной
порции проб. Viewer оценивает размер следующей порции по измеренной
стоимости предыдущей. Отдельный продукт BLAS подготавливается целиком.
На Vulkan нужны аппаратные ray queries и GPU timestamps. Viewer
вычисляет один диффузный отскок от солнца по неподвижной геометрии
поддерживаемой комнаты. Для неполного покрытия он использует свет
окружения. Для страничного экстерьера трассировка использует текущие
подтверждённые terrain и непрозрачные размещения. Неизвестное покрытие,
включая траву и воду, ограничивает вклад. Настройка `"dlaa": true`
совместима с режимом.

По умолчанию viewer выбирает область экстерьера вокруг камеры.
Вложенная настройка `ray_irradiance.receiver` позволяет выбирать её
по видимой поверхности. Например, `{"viewport_uv":[0.5,0.8],
"sample_period_ms":100,"max_age_ms":400}` читает глубину непрозрачной
геометрии около нижней части кадра каждые 100 мс. Координаты измеряются
от верхнего левого угла в диапазоне [0, 1). Пустой пиксель, выход точки
из кадра, смена владельца или истечение срока возвращают свет окружения.
Для новой области нужны подтверждённые поколения геометрии и рассчитанное
освещение.

Проверка страниц размещений и привязок материалов продолжает обход с места
остановки при исчерпании `build_budget_us`. Замена меша на выбранной странице
требует нового подтверждения от рендера для текущей камеры. Неизменившийся
набор страниц сохраняет подтверждение при загрузке или выгрузке соседних
областей. Преобразование геометрии одной страницы terrain выполняется целиком
и может занять больше оставшегося времени.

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

Для запекания дальнего солнечного горизонта из неизменяемых pack-монтов
используйте `mundus-cook sun-horizon-batch OUTPUT_PACK SPACE PAGES.json BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]`.
`PAGES.json` — непустой массив координат базовых terrain pages, например
`[[36,98],[35,98]]`. Повторяющиеся координаты дают одну запись.
`TABLE_BYTES` ограничивает две таблицы высот одной страницы, суммарно
8 байт на интервал. Команда последовательно обрабатывает страницы и
публикует новый pack после успешной проверки всех входов. Порядок
исходных pack-монтов определяет их приоритет. Полученный pack монтируется
поверх них. Одну страницу можно запечь командой
`mundus-cook sun-horizon OUTPUT_PACK SPACE PAGE_X PAGE_Z BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]`.

Записи пространств задают конечные поверхности воды, участки травы
и направленный свет. Трава использует высоту и материал terrain после
применения правок редактора. Индекс V7 хранит базовые объекты и диапазоны
LOD мешей. Размещения ссылаются на базовые объекты по ID.

Wilderness рисует terrain по общей плоской сетке и GPU-данным высот,
нормалей и цветов материалов каждой страницы. Новая ревизия вступает в
силу после подготовки её GPU-ресурсов. Основной вид и вид через портал
запрашивают страницы своего пространства.

`terrain_detail_radius_meters` задаёт горизонтальное расстояние от камеры
до ближайшей точки страницы для загрузки fine-уровня. По умолчанию это
6,5 м, допустимый диапазон — от 0 до 1024 м. Для крупных миров отбор
ограничен окном 5×5 страниц и бюджетом terrain.

`bevy_grass` размещает траву на GPU по данным `GrassPatch`, высотам и
маскам материалов активных fine-страниц. В объекте `terrain_grass`
настройка `radius_meters` задаёт дальность геометрии, а `density_scale`
умножает авторскую густоту. По умолчанию дальность совпадает с радиусом
fine-страниц с нижней границей 1 м, а множитель равен 1. Настройка
`instance_gpu_bytes` задаёт размер буфера одного вида в байтах, по
умолчанию 24 000 000. Карты страниц учитываются в `terrain.gpu_bytes`.
За пределами ближнего слоя материал Wilderness использует дальнее
покрытие `bevy_grass` по тем же авторским участкам.

`bevy_water` рисует авторские поверхности воды с их цветом, прозрачностью,
направлением течения и масштабом волн. `exterior_water.roughness` задаёт
шероховатость поверхности.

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

Включите `profiling.c3_reuse_diagnostics` вместе с
`profiling.shadow_cascade_diagnostics` и `profiling.gpu_frame_timing`,
чтобы записать `c3-reuse.csv` по главной камере и внешнему солнцу.
Матрицы, границы приёмников и наблюдаемые изменения содержимого описывают
гипотетическое повторное использование C3. Статус
`candidate_content_uncertified` требует отдельной проверки силуэтов.
В `shadow-cascade-workload.csv` поля `outside_receiver_*` считают готовые
группы статических экземпляров, чьи полные объёмы лежат за проекцией
приёмников на плоскость света. `receiver_test_cpu_ns` измеряет проверку
объёмов. Оба файла содержат номер строки полёта. Проверка объёмов
выполняется каждые восемь строк и на первом движении после разворота.
Для короткого замера основной траектории `profiling.flight_first_turn_only`
заканчивает полёт после первых 384 м обратного пути. Для малых маршрутов
достаточно четверти длины обратного участка.

Для проверки пространственного отбора включите
`exterior_shadows.c3_receiver_culling` (по умолчанию `false`).
В каждом кадре он отбирает жёсткие группы экземпляров обычного материала
для C3 основного наружного солнца по полному объёму приёмников, включая
перекрытие каскадов и запас для фильтра. Расстояние вдоль луча к солнцу
не ограничено. `receiver_filtered_groups` в строке вида показывает, сколько
групп исключено перед обновлением очереди теней.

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
