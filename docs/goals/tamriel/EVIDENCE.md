# Проверка Portal Lab

Код проверен на `28ce90007f02389ac7d549ea7e8595fcefec8923`,
ветка `goal/engine-foundation`, 19 ноября 2026. Portal Lab состоит из
двух оригинальных пространств с одной двусторонней связью. Результаты
относятся к этому набору. [Статус приёмки](STATE.md)

## Среда и повторение

Windows 10 Pro for Workstations, сборка 19045. Ryzen 7 5800X3D, 32 GiB RAM,
RTX 4070 12 282 MiB, драйвер NVIDIA 621.14, Vulkan. Rust 1.99.1,
Bevy 0.20.1 и bevy_egui 0.43.1. На viewer использован dev без debug symbols,
на cooker и pack probe — release. Окно и portal target 960×600, MSAA
отключён. Present mode оставлен в настройке Bevy по умолчанию. В основных
запусках состояние OS и shader caches не сбрасывалось. Вводилась задержка
60 ms для воспроизводимой проверки поздней подготовки.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:MUNDUS_EDITOR_EVIDENCE = '<пустой локальный каталог для сохранённых слоёв>'
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo test --offline --locked --workspace -- --nocapture
cargo build --offline --locked --workspace
cargo build --offline --locked --release -p mundus-vfs -p mundus-cook --bins --example pack_probe
```

Тест виджетов сообщает путь к сформированному `widget-layer-*`. Чтобы
повторить три последовательных запуска, передайте этот путь как `$layer`
на третьем шаге и используйте новый каталог для каждого `--route`.

```powershell
./target/debug/mundus-viewer.exe --loose data/portal-lab --route artifacts/portal-loose --load-delay-ms 60
./target/release/mundus-cook.exe data/portal-lab local-data/portal-proof
./target/debug/mundus-viewer.exe --pack local-data/portal-proof --route artifacts/portal-packed --load-delay-ms 60
./target/release/mundus-cook.exe data/portal-lab local-data/portal-proof $layer
./target/debug/mundus-viewer.exe --pack local-data/portal-proof --route artifacts/portal-edited --load-delay-ms 60
```

30 тестов прошли. Среди них — проверка реальных файлов, sparse read с offset
выше 4 GiB, 64/65/257 pack keys, старый snapshot во время перепубликации,
совпадение loose и packed overrides, варианты пересечения, и повторное
использование двух render layers за 257 смен пространств. Независимый аудит
проверил итоговое исправление слоёв и сопоставление sparse layer в CLI. В
отдельном Windows probe принудительная остановка писателя после создания
нового shard сохранила прежний каталог побайтно. Следующая попытка
завершила публикацию. Отказ питания и cold-device I/O не проверялись.

## Маршрут и сохранение

Все три запуска завершились с кодом 0. Для loose и исходного cooked pack
совпали SHA-256 всех 11 пар PNG. Каждый маршрут сделал четыре запроса к
пространствам, отбросил один устаревший результат и прошёл проём дважды.
Лог фиксирует первое состояние с нерезидентной целью, запрос до прохода,
позднюю готовность, освобождение исходной области, возврат и закрытие
проёма. Кадры проверены для взгляда сбоку и внутри стандартной ближней
плоскости камеры. В изменённом мире добавилась успешная проверка
удержания в закрытой части рамы.

Запись правок сформирована настоящими egui widget events в тесте, без
ручной сессии на рабочем столе. Тест выбирает placement, меняет позу,
выполняет undo/redo, сужает проём, проводит height/smooth/paint через
границу samples, нажимает Save и открывает слой снова. Полуширина
`courtyard-observatory` изменилась с 1,25 до 0,80, X размещения
`portal-jamb-west` — с −1,4 до −0,9. В обычном runtime после cook/repack
на кадре `10-open.png` виден уменьшенный проём.

| Cook/repack | Подготовка / публикация | Сцены собраны / переиспользованы | Записано payload bytes |
| --- | ---: | ---: | ---: |
| Полный Portal Lab | 5 / 5 ms | 2 / 0 | 11 654 |
| Повтор без изменений | 2 / 1 ms | 0 / 2 | 0 |
| После правок проёма и courtyard | 5 / 6 ms | 1 / 1 | 6 185 |
| Повтор после правок | 2 / 1 ms | 0 / 2 | 0 |

Авторские файлы читаются и хешируются для проверки кэша. Сцена при cache
hit пропускает разбор и повторное преобразование. Индекс проверяется каждый
раз. Repack также читает и проверяет неизменившиеся данные.

## Запуск, память и кадры

Время до GPU-ready отсчитано от первого журнала `SystemInfo` viewer.
Интервалы кадра измерены между вызовами Update в автоматическом маршруте
и включают ожидание событий и сохранение PNG. Они не являются временем
представления кадра. Пики — Windows process peak working set,
с опросом процесса раз в 40 ms.

| Запуск | GPU-ready стартовой сцены | Длительность | Peak working set | p95 / p99 / максимум Update | Кадров >8,33 / >16,67 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Loose | 1 885 ms | 10,217 s | 553,1 MiB | 14,341 / 236,636 / 484,132 ms | 511 / 15 из 633 |
| Packed | 1 911 ms | 10,474 s | 550,8 MiB | 14,383 / 242,615 / 478,107 ms | 516 / 19 из 638 |
| Edited pack | 1 943 ms | 10,390 s | 553,6 MiB | 14,383 / 236,940 / 481,843 ms | 553 / 16 из 642 |

При одной позе для packed run наблюдаемый opaque span GPU p50/p95
составил 0,0276/0,0276 ms с открытым проёмом и 0,0266/0,0276 ms с
закрытым. Аналогичный CPU span составил 0,1109/0,1338 и 0,1099/0,1523 ms.
Анализ использует средние 60% интервалов open/closed по времени получения
сэмплов. Плагин Bevy выдаёт timing spans, которые не изолируют полную
стоимость портального рендера. Постоянная текстура BGRA8 960×600 занимает
2 304 000 байт цветового payload по дескриптору. Depth, промежуточные
ресурсы и VRAM по драйверу не измерялись.

## Контейнер

Повторный release probe на том же коде использовал 257 исходных
продуктов суммарно 6 488 064 байта. Каждый режим сделал 4 112 запросов
полного независимого subresource, после проверки и прогрева корпуса.

| Backend | MiB/s, 1 / 4 worker | p95, 1 / 4 worker |
| --- | ---: | ---: |
| Raw shards | 399,6 / 535,1 | 111,1 / 235,3 µs |
| ZIP STORE | 2 056,4 / 3 400,3 | 26,1 / 67,5 µs |
| Loose | 167,1 / 555,1 | 164,0 / 223,0 µs |

Первая публикация raw заняла 116,927 ms, создание ZIP — 66,405 ms,
raw repack без изменений — 60,374 ms с нулём записанных payload bytes.
ZIP проверяет CRC и держит открытый handle на worker. Raw проверяет
BLAKE3 и открывает shard на запрос. ZIP прочитал 174 587 904 байта
через файловый handle, raw/loose — 103 809 024 байта payload без учёта
системных метаданных. Raw выбран для первой реализации за независимые
проверяемые диапазоны и переиспользование extents с атомарной сменой
каталога. [Формат, ранний профиль RSS и команды probe](../../../crates/mundus-vfs/README.md)

## Локальные доказательства

- `artifacts/portal-lab-28ce900/{loose,packed,edited}/` — PNG, `frames.csv`
  и `render.csv` каждого прохода. `portal-checkpoints.mp4` — 7,79 s из
  контрольных PNG. Непрерывный захват окна оказался недоступен.
- `artifacts/portal-lab-28ce900/{summary.txt,cook.txt,run-measurements.txt,pack-probe.txt}`
  — численные данные. `artifacts/workspace-after-render-slots.log` — тесты.
- SHA-256 авторских файлов в `data/portal-lab/world/portal-lab/`
  приведены в `summary.txt`. Индекс
  `6087d3b57cbf9da9850e7316d3fc82ecd8a74f6fc4eed02ad7d85d636ae7e204`,
  courtyard `664de523012f253b96e659625fd835df0e87c9b6958b8a7d572686d5522c344c`,
  observatory `66d7910344b6b4d4805a543f1a1bda6e1f9a1dc04795a279f28dbbb65b790bea`.
