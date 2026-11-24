# Геометрия и идентичность размещений World V4

Проверенная ревизия `940a034c56129a50841b8f2e10382e94859364d1`.
Обычный `mundus-viewer` выполнил четыре маршрута авторского Portal Lab.
Raw evidence сохранён в `artifacts/geometry-940a034`. Критерии полного
мира сохраняются в [ACCEPTANCE.md](ACCEPTANCE.md).

## Геометрия и размещения

`mundus-cook mesh` использует Rust `meshopt` 0.6.2 и vendored
meshoptimizer 0.25 только на стороне сборки. Три уровня sculpture
сохранили UV-шов и совместный remap позиций, нормалей и UV. Отдельные
диапазоны используют `u64`-адресацию в VFS.

| Меш и LOD | Вершины | Треугольники | Диапазон в payload, байты |
| --- | ---: | ---: | ---: |
| sculpture 0 | 1 423 | 2 784 | `[0, 78944)` |
| sculpture 1 | 188 | 360 | `[78944, 89280)` |
| sculpture 2 | 40 | 70 | `[89280, 91400)` |
| obelisk 0 | 48 | 16 | `[0, 1728)` |

Из 91 400 байт sculpture для первого coarse-запроса loose прочитал
2 120 байт, pack прочитал 25 864 байта одного блока целостности. В
отдельном VFS-тесте повреждение первого блока отклонило fine, сохранив
чтение и декодирование coarse. На промежуточной ревизии `d463b65` viewer
прошёл оба перехода с повреждённым индексом fine на отдельной loose-копии.
LOD 0 остался без GPU-аллокации, а coarse был готов. Путь negative control
сохранён в `artifacts/geometry-runtime-preflight/invalid-fine` и его логах.

При старте два размещения sculpture попали в один подготовленный
opaque render bin Bevy с общими mesh и material handles. Это наблюдение
batch membership. Отдельный счётчик числа отправленных GPU draw calls
остаётся открытым. В открытом портале модель видна в обсерватории.
Её размещение и размещение двора в этот момент используют один handle.
При освобождении двора общий coarse остался доступен обсерватории.
Дворовый obelisk освободил своё GPU-представление и получил новый handle
после возврата. Старые render entities двора уничтожены.

В `mesh-route.csv` одна и та же запись `courtyard/sculpture-west` с
`Inspectable` переживает смену render entity при reload. После reload
камера видит LOD 0 вблизи, отворачивается и
исключает размещение из `VisibleEntities` на LOD 2, затем снова видит его
с LOD 1 на расстоянии. ID, base, pose и marker остаются стабильными.
На отредактированном pack ближние кадры с обычным и ограниченным
бюджетом имеют одинаковую позу. Различается 116 858 пикселей в области
скульптуры по порогу 4 единицы в RGB-канале.

## Editor, cook и варианты запуска

Тест отправил события виджетов egui в обычный редактор, сохранил слой и
открыл его снова. Среди размещений sculpture правка сдвинула только
`sculpture-west` с X −2,2 до −1,7 m. После применения слоя сохранились
marker, base и остальные координаты. В слое также прошли правки стойки портала,
ширины проёма и terrain. Тот же слой применён обычным cooker и просмотрен
через pack. Изменение позы прошло через `Mesh3d` на реальном рендере.

| Cook / repack | Подготовка / публикация | Сцен собрано / переиспользовано | Записано payload bytes |
| --- | ---: | ---: | ---: |
| Исходные данные | 10 / 13 ms | 2 / 0 | 559 909 |
| Повтор без правок | 4 / 7 ms | 0 / 2 | 0 |
| Слой редактора | 7 / 11 ms | 1 / 1 | 23 227 |
| Повтор со слоем | 4 / 7 ms | 0 / 2 | 0 |

После правки переиспользованы обсерватория, обе текстуры и оба меша.
Все 19 пар исходных PNG побайтно совпали в pack и loose. Проверки
texture lifecycle, воды, травы и теней прошли. Прежний индекс V3 получил
код 1 и явную ошибку версии. При бюджете мешей 1 байт viewer завершился
с кодом 1 и указал минимальную потребность 3 848 байт для coarse главной
комнаты. При лимите 5 000 байт, read budget 131 072 байта и обычном
освещении обе coarse-модели работали и маршрут завершился. В near
checkpoint ограниченного запуска виден LOD 2 и зафиксирован `budget_hold`.

## Измерения

Windows 10 build 19045, Ryzen 7 5800X3D, 31,9 GiB RAM, RTX 4070
12 282 MiB, NVIDIA 621.14, Vulkan, 960×600, Rust 1.99.1, Bevy 0.20.1.
Viewer собран в dev без debug symbols, cooker в release.
По одному запуску на строку после предварительных прогонов, с
искусственной задержкой загрузки 80 ms. Кэши ОС и шейдеров оставлены в
текущем состоянии. Quantiles — nearest rank по всем Update-интервалам.

| Маршрут | SystemInfo → GPU-ready / непустой readback | p95 / p99 / max Update, ms | Update > 8,33 / 16,67 ms | Wall | Peak working set |
| --- | ---: | ---: | ---: | ---: | ---: |
| Packed | 3 330 / 3 604 ms | 14,312 / 244,519 / 485,497 | 979 / 28 из 1 007 | 16,866 s | 574,4 MiB |
| Loose | 3 386 / 3 664 ms | 14,517 / 243,856 / 484,587 | 981 / 29 из 1 010 | 16,920 s | 573,3 MiB |
| Edited pack | 3 220 / 3 494 ms | 14,389 / 243,558 / 479,842 | 969 / 30 из 998 | 16,733 s | 573,9 MiB |
| Limited edited pack | 3 244 / 3 517 ms | 17,070 / 246,105 / 481,846 | 973 / 74 из 1 000 | 17,389 s | 572,9 MiB |

Интервалы Update включают pacing, запуск и PNG readback. Peak working set
считан из Windows с интервалом опроса 40 ms. Mesh payload reservation
учитывает готовые, pending и ожидающие освобождения выделения. Фактические
срезы вершин и индексов подтверждены Bevy `MeshAllocator`. Сам резерв
отражает байты геометрии, а суммарные slab allocations и VRAM драйвера
остаются отдельными измерениями.

| Маршрут | Завершённых / отменённых после I/O запросов мешей | Логический / фактический VFS payload с отменами, байты | Peak mesh reservation, байты |
| --- | ---: | ---: | ---: |
| Packed | 12 / 1 | 657 800 / 812 248 | 93 128 |
| Loose | 12 / 1 | 657 800 / 657 800 | 93 128 |
| Edited pack | 12 / 2 | 736 744 / 903 648 | 93 128 |
| Limited edited pack | 3 / 0 | 5 576 / 29 320 | 3 848 |

Независимый warm VFS-прогон отработал 12 раз на 4 096 оригинальных
ресурсах, 768 MiB. Для четырёх потоков медиана пропускной способности
702,7 MiB/s у pack и 468,6 MiB/s у loose. Медианные p95/p99 равны
138,6/184,9 µs и 191,4/243,9 µs соответственно. Для выбранных диапазонов
pack прочитал 3 GiB на 512 MiB запросов. No-change repack переиспользовал
4 096 записей и записал ноль байт. Изменившиеся 192 KiB опубликованы в
новом snapshot, прежний snapshot остался читаем. [Команды и контекст измерения](../../../crates/mundus-vfs/README.md)

## Воспроизведение архивной проверки

Команды ниже используют viewer и cooker из ревизии `940a034c56129a50841b8f2e10382e94859364d1`.
Режим ограниченного бюджета использует отдельный лимит потокового
ресурса этой версии.

В каталоге репозитория запустить следующие команды. Для скрипта
проверки PNG используются Python 3.12 и Pillow. Рабочие каталоги pack
и evidence выбираются свежими.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:MUNDUS_EDITOR_EVIDENCE = 'F:/MundusEngine/.local/editor-evidence'
$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets --jobs 6 -- -D warnings
cargo test --offline --locked --workspace --jobs 6 -- --nocapture 2>&1 | Tee-Object -Variable testLog
$layer = ($testLog | Select-String 'editor widget user layer: ' | Select-Object -Last 1).Line -replace '^.*editor widget user layer: ',''
cargo build --offline --locked --workspace --jobs 6
cargo build --offline --locked --release -p mundus-cook --jobs 6

$pack = 'local-data/portal-lab-v4-reproduction'
$out = 'artifacts/geometry-reproduction'
New-Item -ItemType Directory -Path $out
./target/release/mundus-cook.exe data/portal-lab $pack
./target/release/mundus-cook.exe data/portal-lab $pack
./target/debug/mundus-viewer.exe --pack $pack --route "$out/packed" --load-delay-ms 80 1> "$out/packed.stdout.log" 2> "$out/packed.stderr.log"
./target/debug/mundus-viewer.exe --loose data/portal-lab --route "$out/loose" --load-delay-ms 80 1> "$out/loose.stdout.log" 2> "$out/loose.stderr.log"
./target/release/mundus-cook.exe data/portal-lab $pack $layer
./target/release/mundus-cook.exe data/portal-lab $pack $layer
./target/debug/mundus-viewer.exe --pack $pack --route "$out/edited" --load-delay-ms 80 1> "$out/edited.stdout.log" 2> "$out/edited.stderr.log"
./target/debug/mundus-viewer.exe --pack $pack --route "$out/limited" --load-delay-ms 80 --mesh-gpu-bytes 5000 --mesh-read-bytes 131072
python tools/verify_portal_lab_geometry.py "$out/packed/meshes.csv" --compare-edited "$out/edited/meshes.csv"
python tools/verify_portal_lab_geometry.py "$out/loose/meshes.csv" --loose
python tools/verify_portal_lab_geometry.py "$out/limited/meshes.csv" --limited
python tools/verify_portal_lab_environment.py $out
foreach ($label in @('packed', 'loose', 'edited', 'limited')) {
    python tools/verify_portal_lab_textures.py "$out/$label/textures.csv"
}
```

Прошли 70 тестов, форматирование, Clippy, обе сборки, четыре GPU-маршрута
и три отрицательных контроля проверки геометрии. Трассы, слои, SHA-256
входов и бинарников, PNG, `summary.txt` и `lod-pixel-proof.txt` находятся
в локальной папке доказательств.

Срез использует render entity на размещение и стандартный batching Bevy.
Компактные static instance batches без отдельной ECS-сущности,
большие terrain tiles, полный world startup, presentation time и
длительная трасса памяти остаются открытыми.
