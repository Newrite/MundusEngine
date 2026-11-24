# Texture streaming в Portal Lab

Проверен commit `63cbd18664125722e01bf23e3a0a8be36861648c` на ветке
`goal/engine-foundation`, 19 ноября 2026. Проверка относится к двум
оригинальным областям Portal Lab. [Полная приёмка](STATE.md)

## Данные и реализация

World V2 описывает размер исходного уровня и ключ ресурса. На диске его
уровни RGBA8 sRGB лежат в одной плотно упакованной цепочке. Cooker
проверяет её длину и публикует через обычный VFS. Старый packed World V1
отклонён исполняемым viewer с явным указанием версии. Два исходных
sRGB PNG и воспроизводимые mip chains находятся в `data/`.

Слой residency объединяет спрос главной камеры и видимого проёма по ID.
Переход на другой mip создаёт GPU-текстуру с соответствующим базовым
размером и числом уровней. Материал ждёт подтверждения нового
`GpuImage`. При расчёте резерва учитываются старый и новый ресурсы,
пока их жизненный цикл не подтверждён render world. В steady state
остаётся 4 байта для минимальной замены, если активная текстура ещё
может уменьшиться. Это позволяет избежать тупика downgrade при полном
бюджете без снятия текущего изображения.

В обоих видах на кадре 198 packed-прогона материалы использовали
один `TextureId(34)` для `mosaic`. Та же трасса подтверждает переход
`mosaic` 256×256 → 32×32 → 256×256, удаление `solar` при
снятии спроса, отмену запроса и успешную повторную загрузку.
Для mip 3 в pack запрошен диапазон `344064..349524`.
GPU-текстура с шестью уровнями занимает 5 460 байт по дескриптору.
VFS прочитал 21 844 байта с учётом проверки последнего блока.
Полная цепочка `mosaic` занимает 349 524 байта.

Viewer индексирует ID и смежность при открытии и после замены индекса
в редакторе. Выбор проёма и проверка пересечения перебирают связи только
текущей области. Регрессия добавляет 1 024 посторонних портала и
подтверждает сохранение исходного порядка при равном приоритете.

## Результаты

При сборке использованы Rust 1.99.1 и Bevy 0.20.1. Viewer собран
в dev без debug symbols, cooker — release. Среда: Windows 10 build
19045, Ryzen 7 5800X3D, 32 GiB RAM, RTX 4070 12 282 MiB, NVIDIA 621.14,
Vulkan и 960×600. В конфигурации маршрута введена задержка 80 ms.
OS и shader caches не сбрасывались. Обычные лимиты в viewer —
64 MiB GPU payload и 16 MiB VFS payload на запрос с его блоками.
Limited run использует 110 000 и 90 000 байт соответственно.

| Маршрут | Логические / прочитанные bytes | Max GPU reservation, bytes | Длительность | Peak working set |
| --- | ---: | ---: | ---: | ---: |
| Packed | 2 386 592 / 2 424 816 | 699 048 | 11,942 s | 551,5 MiB |
| Loose | 2 386 592 / 2 386 592 | 699 048 | 11,911 s | 553,9 MiB |
| Edited pack | 2 736 116 / 2 774 340 | 458 748 | 12,056 s | 545,0 MiB |
| Limited edited pack | 682 656 / 720 880 | 109 224 | 11,877 s | 552,4 MiB |

Подсчёт включает успешные чтения отменённых запросов. VFS считает
байты, полученные через файловый handle, включая блоки проверки.
Физическое чтение накопителя и read-ahead ОС отдельно не измерялись.
GPU reservation считается
по дескрипторам подтверждённых и ожидаемых ресурсов. Фактическая
VRAM драйвера не измерялась. Peak working set записан из Windows по
процессу с опросом раз в 40 ms.

| Маршрут | От SystemInfo до GPU-ready / до непустого readback | p95 / p99 / max Update ms | Интервалов >8,33 / >16,67 ms |
| --- | ---: | ---: | ---: |
| Packed | 2 578 / 2 835 ms | 12,840 / 240,766 / 488,393 | 627 / 17 из 756 |
| Loose | 2 484 / 2 784 ms | 13,725 / 242,147 / 481,390 | 641 / 18 из 752 |
| Edited pack | 2 740 / 2 996 ms | 12,761 / 239,283 / 484,005 | 674 / 18 из 777 |
| Limited edited pack | 2 118 / 2 798 ms | 13,729 / 239,287 / 482,116 | 630 / 22 из 753 |

Непустой readback подтверждён снимком с несколькими цветами. Проверка
добавлена после выявления стартового кадра из одного цвета фона.
Интервалы Update учитывают pacing и запись PNG. Эти числа не измеряют
presentation time и не подтверждают бюджеты Tamriel.

Все четыре запуска вышли с кодом 0 и подтвердили два пересечения
проёма. SHA-256 совпал у всех 13 пар кадров packed/loose. В обычный
pack включён слой, записанный egui widget test. После cook одна сцена
пересобрана, одна переиспользована. Две текстуры и соседняя сцена
сохранили extents. Записано 6 402 байта index и изменённой сцены.
Повторный cook записал ноль payload bytes в pack. Входные authored mip
chains при cook проверяются и копируются в staging.

## Повторение архивной проверки

Команды ниже используют viewer и cooker из ревизии `63cbd18664125722e01bf23e3a0a8be36861648c`.
Режим ограниченного бюджета использует отдельный лимит потокового
ресурса этой версии.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:MUNDUS_EDITOR_EVIDENCE = '<локальная папка слоёв редактора>'
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo test --offline --locked --workspace -- --nocapture
cargo build --offline --locked --workspace
cargo build --offline --locked --release -p mundus-cook
```

Прошли 42 теста, включая V1 rejection, нечётные размеры mip, границы
бюджета, cache invalidation, ошибки размерности и редактор. Ревью
проверило диапазоны, подтверждение аллокаций, входные ссылки и
освобождение. Проверка трассы отклоняет отсутствие настоящего eviction
и незавершённый запрос, который выдаётся за переход под меньшим бюджетом.

```powershell
./target/release/mundus-cook.exe data/portal-lab local-data/portal-v2
./target/debug/mundus-viewer.exe --pack local-data/portal-v2 --route artifacts/portal-v2-packed --load-delay-ms 80
./target/debug/mundus-viewer.exe --loose data/portal-lab --route artifacts/portal-v2-loose --load-delay-ms 80
python tools/verify_portal_lab_textures.py artifacts/portal-v2-packed/textures.csv
python tools/verify_portal_lab_textures.py artifacts/portal-v2-loose/textures.csv
./target/release/mundus-cook.exe data/portal-lab local-data/portal-v2 $layer
./target/debug/mundus-viewer.exe --pack local-data/portal-v2 --route artifacts/portal-v2-edited --load-delay-ms 80
./target/debug/mundus-viewer.exe --pack local-data/portal-v2 --route artifacts/portal-v2-limited --load-delay-ms 80 --texture-gpu-bytes 110000 --texture-read-bytes 90000
python tools/verify_portal_lab_textures.py artifacts/portal-v2-edited/textures.csv
python tools/verify_portal_lab_textures.py artifacts/portal-v2-limited/textures.csv --limited
```

`$layer` — каталог `widget-layer-*`, напечатанный тестом
`editor_widgets_save_reopen`. Для повторения на той же машине используйте
новые каталоги вывода. Сырые данные итогового запуска находятся в
`artifacts/texture-63cbd18/`, включая PNG, `textures.csv`, `frames.csv`,
`render.csv`, `cook.txt` и `input-and-start.txt` с SHA-256 источников.
Тесты сохранены в `artifacts/workspace-texture-tests.log`.
