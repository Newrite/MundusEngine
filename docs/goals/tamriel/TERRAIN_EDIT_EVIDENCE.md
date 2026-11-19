# Живая правка общего края terrain

Проверенная ревизия движка `1ab55ebec0e39d36dc0eb869fc3b5487c9c500e1`.
World V5 и sparse layer используют прежний wire-формат. Raw evidence
сохранён в `artifacts/terrain-edit-1ab55eb`. Полный scope остаётся в
[ACCEPTANCE.md](ACCEPTANCE.md).

## Смена GPU-покрытия

Кисть, undo и redo сообщают страницы, затронутые семплами и normal halo.
Для каждой работы копируется до 361 семпла из авторской сетки. Снимок
страницы и cooker используют общую тесселляцию. Тесты сравнивают
результаты обоих LOD и проверяют выборку после изменения исходной сетки.

Скриптовый GPU-маршрут вызывает те же `apply_terrain`, `undo`, `redo`
и `save`, что редактор. Отдельный egui test отправляет события мыши
виджетам и проверяет forwarding эффекта, сохранение и reopening.
В GPU-прогоне серия из двух мазков высоты, undo и redo дала четыре
поколения. Загрузка первого результата началась до следующей правки.
Трасса отбросила один устаревший результат. Обе подтверждённые coarse
замены `[1,0]` и `[1,1]` привязались за одно обновление на кадре 375.
После смены coarse обычный streaming восстановил fine и траву.

Во всех 106 наблюдениях обычного live-прогона шесть страниц сохраняли
готовность, а room root, его ревизия, размещения, page entities и
материалы оставались стабильны. Четыре незатронутые страницы сохранили
исходные mesh handles. На кадрах с одинаковой камерой изменились 13 440
пикселей сада по порогу четыре единицы в RGB-канале. Независимый
валидатор отклонил трассы с односторонней заменой, неподтверждённой
загрузкой GPU и пропуском готовности комнаты.

При лимите 25 000 B viewer удержал всю группу, показал статус `held`
и зарезервировал не более 23 280 B. Оба кадра сада совпали в контрольной
области, а передача новых bindings отсутствует во всех 13 наблюдениях
этого прогона. Save сформировал тот же файл слоя по SHA-256, что
обычный вариант с применившейся правкой.

## Save, cook и перезапуск

Сохранённый слой содержит 109 изменённых высот. Обычный `mundus-cook`
пересобрал четыре LOD payload двух средних страниц. На общем крае
изменилось 13 образцов. Две копии каждого из семи общих краёв остались
побайтно равны. Полностью сохранились оба scene products и 15 из 19
pack entries. Follow-up repack переиспользовал все 19 и записал ноль байт.

| Cook / repack | Prep / publish | Сцен собрано / переиспользовано | LOD страниц собрано / переиспользовано | Записано payload, B |
| --- | ---: | ---: | ---: | ---: |
| Исходные данные | 28 / 11 ms | 2 / 0 | 12 / 0 | 597 980 |
| Повтор | 8 / 7 ms | 0 / 2 | 0 / 12 | 0 |
| Слой live editor | 15 / 12 ms | 0 / 2 | 4 / 8 | 13 032 |
| Повтор со слоем | 9 / 7 ms | 0 / 2 | 0 / 12 | 0 |

На той же камере `terrain-edit-before.png` совпал с `21-terrain-fine.png`
из исходного pack, а `terrain-edit-after.png` — с тем же контрольным
кадром из repack после перезапуска. Оба совпадения подтверждены SHA-256
в `restart-readbacks.txt`. Изменённый packed ракурс также прошёл полный
двусторонний маршрут. Все 22 исходных PNG совпали между pack, cooked
loose и authoring. Все пять обычных вариантов, включая ограничение
terrain I/O, подтвердили terrain, mesh, textures, воду, траву и тени.

## Измерения живой правки

Windows 10 build 19045, Ryzen 7 5800X3D, RTX 4070, Vulkan, 960×600.
Rust 1.99.1, Bevy 0.20.1. Viewer собран в dev без debug symbols,
cooker в release. Кэши ОС и шейдеров оставлены в текущем состоянии.
В live route искусственно введена задержка 180 ms на задания.
Обычные portal маршруты использовали 80 ms и заняли 18,56–19,68 s.

| Live вариант | Wall, s | Peak working set, MiB | Peak terrain reservation, B | Покадровых наблюдений | Изменение пикселей сада |
| --- | ---: | ---: | ---: | ---: | ---: |
| Обычный | 6,163 | 556,5 | 183 048 | 106 | 13 440 |
| Preview под лимитом 25 000 B | 3,907 | 540,4 | 23 280 | 13 | 0 |

От первого наблюдения четвёртого поколения до публикации прошло
575,573 ms. Для 105 зарегистрированных интервалов после первой строки
обычного наблюдения p95/p99/max равны 12,008/247,837/248,912 ms по методу
nearest rank. Интервалы включают ожидание контрольных readbacks и не
дают presentation timestamps. Working set опрашивался раз в 40 ms.
Terrain reservation считает mesh payload, включая одновременно живые
старые и новые выделения. Прикладная метрика отделена от физической VRAM.

## Воспроизведение

Команды выполняются из корня репозитория. Папки ниже должны быть свежими.
Для Python-валидаторов используется Python 3.12 с Pillow.

```powershell
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:PYTHONDONTWRITEBYTECODE = '1'
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets --jobs 6 -- -D warnings
cargo test --offline --locked --workspace --jobs 6
cargo build --offline --locked --workspace --jobs 6
cargo build --offline --locked --release -p mundus-cook --jobs 6

$root = 'artifacts/terrain-edit-reproduction'
./target/debug/mundus-viewer.exe --loose data/portal-lab --editor "$root/layer-live" --terrain-edit-route "$root/live" --load-delay-ms 180
./target/debug/mundus-viewer.exe --loose data/portal-lab --editor "$root/layer-held" --terrain-edit-route "$root/held" --load-delay-ms 180 --terrain-gpu-bytes 25000 --expect-terrain-edit-hold
python tools/verify_portal_lab_terrain_edit.py "$root/live"
python tools/verify_portal_lab_terrain_edit.py "$root/held" --held
Get-FileHash "$root/layer-live/world/portal-lab/edits.json", "$root/layer-held/world/portal-lab/edits.json"

$pack = 'local-data/portal-lab-live-reproduction'
./target/release/mundus-cook.exe data/portal-lab $pack
./target/debug/mundus-viewer.exe --pack $pack --route "$root/baseline" --load-delay-ms 80
./target/release/mundus-cook.exe data/portal-lab $pack "$root/layer-live"
./target/debug/mundus-viewer.exe --pack $pack --route "$root/edited" --load-delay-ms 80
Get-FileHash "$root/live/terrain-edit-after.png", "$root/edited/21-terrain-fine.png"
```

Воспроизведение матрицы pack, cooked loose, authoring, edited и limited
описано в [отчёте V5](TERRAIN_EVIDENCE.md). Для слоя этого live-маршрута
`verify_portal_lab_environment.py` вызывается с `--height-edit`.
Прошли 89 тестов, обе сборки, форматирование, Clippy с `-D warnings`,
два live и пять обычных GPU-прогонов.

Первичная публикация покрытия комнаты редактора и полный сброс при
потере её допуска выполняют один ECS update пропорционально числу coarse
страниц. Выбор покрытия для большого пространства при движении камеры,
компактные статические batches, cold startup, presentation time и
длительное plateau остаются открытыми.
