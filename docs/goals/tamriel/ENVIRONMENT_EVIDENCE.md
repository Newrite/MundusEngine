# Вода, трава, солнце и тени в Portal Lab

Проверенная ревизия `c854c346e0829edd82211330e78f25798d0cd701`.
Данные World V3 и параметры проверки заданы в [плане](ENVIRONMENT_PLAN.md).
Все три маршрута выполнены на авторских данных Portal Lab через обычный
viewer, общий VFS и стандартный cooker.

## Сцена и маршрут

- Во дворе есть конечный восьмиугольный бассейн и наклонное русло.
  Вода использует прозрачный PBR-материал с движущимися нормалями.
  При смене фазы с 0 до 1,75 s с неподвижной камеры изменились
  94 721 пиксель на каждом маршруте. В контрольных областях бассейна
  и русла изменились 40 055 и 3 226 пикселей. Верхняя область фона
  совпала. Порог измерения равен четырём единицам в одном RGB-канале.
- Трава генерируется партиями на загружаемой сетке terrain. Участки
  ограничены покрытием сетки, учитывают материал после правок и делят
  бюджет до 32 768 кандидатов на резидентную область. Во дворе из 603
  кандидатов принято 288 травинок в двух мешах. После сохранения слоя
  редактора принято 135. На кадре сада в области правки различаются
  79 552 пикселя.
- Каждая камера использует свет своего пространства. Готовность двора
  подтверждена с 64 подготовленными пакетами теневых команд в каждом
  виде. После правки зарегистрировано 62. Обсерватория использует
  отдельный тёплый направленный свет с выключенными тенями. При
  выключении теней с той же позиции стало светлее 32 056 пикселей в
  исходном дворе и 24 251 в изменённом. В обоих случаях число
  потемневших пикселей по тому же порогу равно нулю. Маршрут перед
  выходом включил тени и дождался повторной готовности.
- Каждый маршрут завершился с кодом 0, запросил пространства четыре
  раза, отбросил один устаревший результат и подтвердил два перехода,
  удержание камеры у закрытого проёма и освобождение удалившейся
  комнаты. Все 17 пар PNG исходных packed и loose запусков побайтно
  совпали по SHA-256. Валидатор texture lifecycle прошёл во всех трёх.

Слой правок получен через события виджетов egui в тесте
`editor_widgets_save_reopen`. Тест изменил положение объекта, проём,
высоту и материал terrain, сохранил слой и открыл его заново.
Обычный `mundus-cook` применил этот слой к тому же pack, после чего
изменённый двор показан обычным viewer. Файлы слоя сохранены с raw evidence.

| Cook / repack | Подготовка / публикация | Сцен собрано / переиспользовано | Записано payload bytes |
| --- | ---: | ---: | ---: |
| Исходные данные | 6 / 8 ms | 2 / 0 | 450 849 |
| Повтор без правок | 3 / 5 ms | 0 / 2 | 0 |
| Слой редактора | 5 / 9 ms | 1 / 1 | 8 254 |
| Повтор со слоем | 3 / 4 ms | 0 / 2 | 0 |

При записи слоя VFS переиспользовал три записи. Повторный cook
переиспользовал все пять. Запуск World V2 завершился с кодом 1 и
сообщением `Version { record: "world index", found: 2 }`.

## Измерения

Windows 10 build 19045, Ryzen 7 5800X3D, 31,9 GiB RAM, RTX 4070
12 282 MiB, NVIDIA 621.14, Vulkan, 960×600. Rust 1.99.1 и Bevy 0.20.1.
Viewer собран в dev с отключёнными debug symbols, cooker в release.
Каждый маршрут запущен один раз после предварительных GPU-прогонов,
с искусственной задержкой загрузки 80 ms. Кэши ОС и шейдеров оставлены
в текущем состоянии.

| Маршрут | SystemInfo → GPU-ready / непустой readback | p95 / p99 / max Update, ms | Update > 8,33 / 16,67 ms | Длительность процесса | Peak working set |
| --- | ---: | ---: | ---: | ---: | ---: |
| Packed | 3 514 / 3 784 ms | 14,085 / 244,346 / 487,837 | 946 / 27 из 972 | 16,151 s | 571,1 MiB |
| Loose | 3 129 / 3 484 ms | 14,614 / 246,499 / 483,800 | 924 / 27 из 950 | 15,968 s | 568,9 MiB |
| Edited pack | 3 262 / 3 526 ms | 14,403 / 247,005 / 482,905 | 937 / 27 из 961 | 15,942 s | 569,1 MiB |

Интервалы Update включают pacing, запуск и запись PNG. Peak working set
получен из счётчика процесса Windows с опросом раз в 40 ms. В packed
прогоне логически запрошено 2 736 116 байт текстур, прочитано 2 774 340
с блоками проверки. Loose прочитал ровно 2 736 116 байт. Максимум
зарезервированных payload bytes для текстур составил 699 048 в обоих.
После правки pack прочитал 3 123 864 байта при 3 085 640 логических
и максимальном резерве 458 748 байт.

Для packed GardenShadows записано 34 GPU timestamps общего
`per_view_shadow_pass`. Медиана 0,001024 ms, максимум 0,002048 ms.
Такой же диапазон получился при выключенных тенях, поскольку этот span
измеряет и пустые проходы. Наличие теневых команд подтверждает
счётчик подготовленных пакетов, а их видимый эффект подтверждает
контрольный кадр. Отдельная стоимость портального вида, presentation
time, фактическая VRAM и длительное плато памяти остаются открытыми.
Порог полного мира требует целевого набора и большого маршрута.

## Воспроизведение

Команды запускаются из корня репозитория. Для валидатора снимков нужны
Python 3.12 и Pillow. Для каждого запуска используйте новый каталог
артефактов. Слой редактора выбирается по строке `editor widget user layer`
в выводе тестов.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:MUNDUS_EDITOR_EVIDENCE = 'F:/MundusEngine/.local/editor-evidence'
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets --jobs 6 -- -D warnings
cargo test --offline --locked --workspace --jobs 6 -- --nocapture 2>&1 | Tee-Object -Variable testLog
$layer = ($testLog | Select-String 'editor widget user layer: ' | Select-Object -Last 1).Line -replace '^.*editor widget user layer: ',''
cargo build --offline --locked --workspace --jobs 6
cargo build --offline --locked --release -p mundus-cook --jobs 6

$env:RUST_LOG = 'info,wgpu_core=warn,wgpu_hal=error'
$pack = 'local-data/portal-lab-v3-reproduction'
$evidence = 'artifacts/environment-reproduction'
New-Item -ItemType Directory -Path $evidence
./target/release/mundus-cook.exe data/portal-lab $pack
./target/release/mundus-cook.exe data/portal-lab $pack
./target/debug/mundus-viewer.exe --pack $pack --route "$evidence/packed" --load-delay-ms 80 1> "$evidence/packed.stdout.log" 2> "$evidence/packed.stderr.log"
./target/debug/mundus-viewer.exe --loose data/portal-lab --route "$evidence/loose" --load-delay-ms 80 1> "$evidence/loose.stdout.log" 2> "$evidence/loose.stderr.log"
./target/release/mundus-cook.exe data/portal-lab $pack $layer
./target/release/mundus-cook.exe data/portal-lab $pack $layer
./target/debug/mundus-viewer.exe --pack $pack --route "$evidence/edited" --load-delay-ms 80 1> "$evidence/edited.stdout.log" 2> "$evidence/edited.stderr.log"
python tools/verify_portal_lab_environment.py $evidence
foreach ($label in @('packed', 'loose', 'edited')) {
    python tools/verify_portal_lab_textures.py "$evidence/$label/textures.csv"
}
```

Прошли 55 тестов, форматирование, Clippy с `-D warnings`, обе сборки и
GPU-маршруты. Три отрицательных контроля валидатора отклонены. Сохранились
сырые PNG, frames, render и textures CSV, хеши входов, журналы runtime и
cooker в локальном `artifacts/environment-c854c34`.
