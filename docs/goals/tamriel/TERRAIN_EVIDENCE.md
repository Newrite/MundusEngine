# Адресуемые страницы terrain World V5

Проверенная ревизия маршрутов `98c4ef1428853c75f07b570fada2472bb0d25278`.
Raw evidence сохранён в `artifacts/terrain-98c4ef1`. Приёмка полного
мира остаётся в [ACCEPTANCE.md](ACCEPTANCE.md).

## Топология и формат

Авторский двор содержит 49×33 образца на прежней площади 6×4 m.
Независимая проверка всех 1 617 образцов подтвердила совпадение material ID
и высот исходной поверхности с погрешностью до 3e-8 m на непрерывной
выборке. Cooked-сцена хранит layout, а место каждого payload вычисляется
по координате и LOD. Ключ относится к одному пространству и одному тайлу.

| Полная страница 16×16 ячеек | Вершины | Треугольники | VFS payload |
| --- | ---: | ---: | ---: |
| Coarse | 73 | 80 | 1 314 B |
| Fine | 289 | 512 | 5 202 B |

CPU-проверки покрыли 256 форм прямоугольных страниц, включая неполные
последние тайлы. Подтверждены winding, полное покрытие без отверстий,
общие граничные сегменты, высоты, нормали и material ID. Нормаль на
границе использует соседний исходный образец. Повреждённая длина,
невалидные значения и потеря точности координаты отклоняются.

## GPU и round trip редактора

В обычном запуске игра и редактор готовят меши и грубое покрытие
террейна параллельно. Начальный дальний тайл может стать резидентным до
готовности всей комнаты. Главная камера сначала готовит проход
террейна и добавляет слой остальных объектов после подтверждения
его пайплайнов. При отключённом или удержанном бюджетом обзоре
достаточно ближнего coarse покрытия. Уточнение рельефа продолжает
стримиться после этого переключения.

В нативном Coastal при 3440×1440 остальные слои открылись через
0,88 с после публикации комнаты в редакторе и через 0,58 с в игре.
Оба запуска дошли до GPU ready.
[Редактор](../../../artifacts/streaming-throughput/terrain-first-editor-233306/stderr.log)
и [игра](../../../artifacts/streaming-throughput/terrain-first-game-233306/stderr.log).

- Запуск записал готовность всех шести coarse-страниц в исходной позе.
  Затем инструментированный маршрут перевёл камеру к саду и держал
  optional fine выключенным до подтверждённого `00-terrain-startup-coarse`.
  Дальнейшие шаги восстановили исходную позу и обычную политику LOD.
- С одной и той же позы `20-terrain-mixed` показал две fine-страницы
  рядом с четырьмя coarse, а `21-terrain-fine` — шесть fine.
  Средний стык соединял coarse `[1,0]` и fine `[1,1]`. Контроль downgrade
  вернул набор 4/2 и исходные coarse handles. GPU подтверждён через
  `RenderMesh`, срезы MeshAllocator, material readiness и реальные
  readback. Трава подгружается с fine и снимается вместе с ним.
- Тест отправил события виджетов редактора и сохранил height, smooth
  и paint кистью радиуса 0,7 m через границу z=5. После reopening, cook,
  repack и GPU-запуска изменились две пространственные страницы. Из
  17 образцов на среднем стыке изменились 13, а обе копии каждого из семи
  общих краёв остались побайтно равны. Трава в fine-контроле изменилась
  с 288 до 264 травинок. В области сада изменилось 10 582 пикселя.
- Во всех пяти запусках подтверждены оба portal crossing. Каждый из
  22 PNG совпал по SHA-256 между исходным pack, cooked loose и authoring.
  Трассы texture и mesh streaming, а также проверки воды, травы, теней
  и сохранения placement прошли. Лимит чтения 2 000 B оставил шесть
  coarse-страниц при полноценном маршруте. Будучи мелкими, эти payload
  читаются через pack без дополнительного блока данных.
- Старый World V4 завершился с кодом 1 и явной ошибкой версии. Отдельный
  cooked-loose контроль с `NaN` в обязательной coarse-странице завершился
  с кодом 1 и сообщением об ошибке декодирования конкретного ресурса.

| Cook / repack | Prep / publish | Сцен собрано / переиспользовано | Страниц LOD собрано / переиспользовано | Опубликовано payload, B |
| --- | ---: | ---: | ---: | ---: |
| Исходный двор | 27 / 12 ms | 2 / 0 | 12 / 0 | 597 980 |
| No-change | 8 / 6 ms | 0 / 2 | 0 / 12 | 0 |
| Слой редактора | 17 / 9 ms | 1 / 1 | 4 / 8 | 35 197 |
| No-change со слоем | 8 / 6 ms | 0 / 2 | 0 / 12 | 0 |

Слой редактора также меняет размещение и проём, поэтому repack
публикует сцену и индекс вместе с четырьмя страницами. Тест отдельной
чистой правки terrain сохранил оба scene products и переиспользовал
15 из 19 записей pack.

## Измерения маршрута

Windows 10 build 19045, Ryzen 7 5800X3D, 31,9 GiB RAM, RTX 4070
12 282 MiB, NVIDIA 621.14, Vulkan, 960×600, Rust 1.99.1, Bevy 0.20.1.
Viewer собран в dev без debug symbols, cooker в release. Одна попытка
на строку после предварительного прогона, без сброса ОС и shader caches.
`--load-delay-ms 80` задаёт искусственную задержку. Ready и coarse
readback используют часы маршрута и учитываются раздельно. Readback
включает перемещение к инструментированной позе и обнаружение готового PNG.

| Источник | Ready / coarse readback, ms | p95 / p99 / max Update, ms | Update > 8,33 / 16,67 ms | Wall, s | Peak working set, MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Packed | 2 386 / 2 449 | 16,842 / 247,942 / 489,897 | 1 111 / 60 из 1 145 | 19,586 | 577,2 |
| Cooked loose | 2 370 / 2 434 | 14,721 / 247,564 / 481,845 | 1 121 / 35 из 1 152 | 19,326 | 580,1 |
| Authoring loose | 2 370 / 2 433 | 14,640 / 246,707 / 480,038 | 1 118 / 33 из 1 148 | 19,282 | 575,4 |
| Edited pack | 2 343 / 2 405 | 14,462 / 246,793 / 481,453 | 1 122 / 33 из 1 154 | 19,260 | 577,1 |
| Edited pack, ограничение I/O | 2 136 / 2 437 | 14,953 / 247,386 / 481,673 | 1 036 / 35 из 1 071 | 18,325 | 561,9 |

Интервалы Update включают pacing, старт и сохранение контрольных PNG.
Квантили рассчитаны nearest rank. Windows peak working set опрашивался
раз в 40 ms. Presentation time и длительное плато остаются открытыми.

| Источник | Завершённых чтений / сборок | Логические / фактически прочитанные VFS байты terrain | Peak terrain reservation, B |
| --- | ---: | ---: | ---: |
| Packed | 42 | 171 828 / 171 828 | 154 272 |
| Cooked loose | 42 | 171 828 / 171 828 | 154 272 |
| Authoring loose | 42 | 171 828 / 0 | 154 272 |
| Edited pack | 42 | 171 828 / 171 828 | 152 544 |
| Edited pack, ограничение I/O | 12 | 15 768 / 15 768 | 23 280 |

Авторский путь читает JSON сцены, затем строит страницы из её снимка.
Показатель VFS учитывает только независимые terrain page payload.
В обычных прогонах два прочитанных fine результата стали устаревшими
до публикации. Они учтены в 42 чтениях. Резерв считает pending,
resident и ожидающие освобождения mesh payload, включая траву.
Общий объём allocator slabs, material metadata и VRAM драйвера
остаются отдельными измерениями.

## Масштабирование cook

Проверка генератора `a4e63c6959c760362f6c6d14234c4494a75008f6`
с cooker `3765e10`. Rust 1.99.1 x86_64-msvc, release, Windows 10 build
19045, Ryzen 7 5800X3D, 31,9 GiB RAM, Samsung 870 EVO 4 TB SATA, NTFS.
Каждая строка — отдельный процесс и один запуск. Для первого запуска
использован свежий pack. Кэш ОС оставлен в текущем состоянии. Пиковый
working set считан через счётчик процесса Windows с опросом раз в 10 ms.
Пропускная способность выражена в пространственных страницах за секунду
wall time. У каждой страницы пара coarse/fine продуктов.

| Сетка / операция | Wall, s | Prep / publish, s | Страниц/s | Пик, MiB | LOD продуктов собрано / переиспользовано | Опубликовано payload, B |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 513×513 / fresh | 4,722 | 4,106 / 0,374 | 216,8 | 20,73 | 2 048 / 0 | 6 672 921 |
| 513×513 / no-change | 1,557 | 0,946 / 0,387 | 657,8 | 20,46 | 0 / 2 048 | 0 |
| 513×513 / seam edit | 1,999 | 1,413 / 0,399 | 512,2 | 20,49 | 4 / 2 044 | 13 032 |
| 513×513 / no-change со слоем | 1,426 | 0,838 / 0,386 | 718,1 | 20,52 | 0 / 2 048 | 0 |
| 1025×1025 / fresh | 19,523 | 17,202 / 1,549 | 209,8 | 68,46 | 8 192 / 0 | 26 690 075 |
| 1025×1025 / no-change | 7,469 | 5,134 / 1,670 | 548,4 | 68,48 | 0 / 8 192 | 0 |
| 1025×1025 / seam edit | 7,208 | 4,729 / 1,687 | 568,2 | 68,53 | 4 / 8 188 | 13 032 |
| 1025×1025 / no-change со слоем | 6,446 | 4,212 / 1,485 | 635,4 | 68,54 | 0 / 8 192 | 0 |

VFS прочитал и декодировал 17 общих граничных вершин из обоих LOD до и
после правки. Дальние страницы `[31,31]` и `[63,63]` побайтно совпали.
После seam edit 2 046 и 8 190 записей соответственно сохранили прежние
extents. Изменились только четыре page payload. Cooker по-прежнему читает
и проверяет всю исходную сетку одного пространства, стадирует и хеширует
переиспользованные продукты. Подготовка топологии и кодирование идут
по одной странице, ограничивая память промежуточных продуктов.

```powershell
cargo build --release --offline --locked -p mundus-cook --bin mundus-cook
cargo build --release --offline --locked -p mundus-world --example terrain_corpus
$root = 'local-data/terrain-scale-1025-reproduction'
./target/release/examples/terrain_corpus.exe $root 1025 1025
./target/release/mundus-cook.exe "$root/source" "$root/pack"
./target/release/mundus-cook.exe "$root/source" "$root/pack"
./target/release/mundus-cook.exe "$root/source" "$root/pack" "$root/user-layer"
./target/release/mundus-cook.exe "$root/source" "$root/pack" "$root/user-layer"
```

Хеши исполняемых файлов, команды, журналы и сравнение каталогов
сохранены в локальном `artifacts/terrain-scale-a4e63c6`.

## Воспроизведение Portal Lab

Для валидатора PNG используются Python 3.12 и Pillow. Запускайте из
корня репозитория со свежими pack и evidence путями.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:PYTHONDONTWRITEBYTECODE = '1'
$env:MUNDUS_EDITOR_EVIDENCE = 'F:/MundusEngine/.local/editor-evidence'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets --jobs 6 -- -D warnings
cargo test --offline --locked --workspace --jobs 6 -- --nocapture 2>&1 | Tee-Object -Variable testLog
$layer = ($testLog | Select-String 'editor widget user layer: ' | Select-Object -Last 1).Line -replace '^.*editor widget user layer: ',''
cargo build --offline --locked --workspace --jobs 6
cargo build --offline --locked --release -p mundus-cook --jobs 6

$pack = 'local-data/portal-lab-v5-reproduction'
$out = 'artifacts/terrain-reproduction'
New-Item -ItemType Directory -Path $out
./target/release/mundus-cook.exe data/portal-lab $pack
./target/release/mundus-cook.exe data/portal-lab $pack
./target/release/mundus-cook.exe --loose data/portal-lab "$out/cooked-loose"
./target/debug/mundus-viewer.exe --pack $pack --route "$out/packed" --load-delay-ms 80 1> "$out/packed.stdout.log" 2> "$out/packed.stderr.log"
./target/debug/mundus-viewer.exe --loose "$out/cooked-loose" --route "$out/loose" --load-delay-ms 80 1> "$out/loose.stdout.log" 2> "$out/loose.stderr.log"
./target/debug/mundus-viewer.exe --loose data/portal-lab --route "$out/authoring" --load-delay-ms 80
./target/release/mundus-cook.exe data/portal-lab $pack $layer
./target/release/mundus-cook.exe data/portal-lab $pack $layer
./target/release/mundus-cook.exe --loose data/portal-lab "$out/cooked-loose-edited" $layer
./target/debug/mundus-viewer.exe --pack $pack --route "$out/edited" --load-delay-ms 80 1> "$out/edited.stdout.log" 2> "$out/edited.stderr.log"
./target/debug/mundus-viewer.exe --pack $pack --route "$out/limited" --load-delay-ms 80 --terrain-read-bytes 2000

python tools/verify_portal_lab_terrain.py "$out/packed/terrain.csv"
python tools/verify_portal_lab_terrain.py "$out/loose/terrain.csv"
python tools/verify_portal_lab_terrain.py "$out/authoring/terrain.csv" --authoring
python tools/verify_portal_lab_terrain.py "$out/edited/terrain.csv" --compare-edited "$out/cooked-loose" "$out/cooked-loose-edited"
python tools/verify_portal_lab_terrain.py "$out/limited/terrain.csv" --limited
python tools/verify_portal_lab_environment.py $out
python tools/verify_portal_lab_geometry.py "$out/packed/meshes.csv" --compare-edited "$out/edited/meshes.csv"
foreach ($label in @('packed', 'loose', 'authoring', 'edited', 'limited')) {
    python tools/verify_portal_lab_textures.py "$out/$label/textures.csv"
}
```

Прошли 82 теста, обе сборки, форматирование, Clippy с `-D warnings` и пять
GPU-маршрутов. Версия V4 и повреждённая coarse-страница отклонены.

Текущий viewer удерживает полное coarse покрытие каждого допущенного
пространства. При движении камеры обновление спроса всё ещё может
обходить покрытые страницы. При правке в живом редакторе применяется
новая ревизия комнаты и размещения страниц загружаются заново. Непрерывная
передача от прежней ревизии к новой остаётся открытой. Замеры runtime
большого мира, cold I/O, presentation и длительного plateau ещё нужны.
