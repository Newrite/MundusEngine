# Нагрузочный exterior на оригинальных данных

Небольшие образцы по-прежнему проверяют форматы и преобразование
ассетов. Нагрузочный мир проверяет реальные пути World V7, cook,
repack, VFS, CPU и GPU. В нём используются собственные процедурные
данные и исходные ресурсы Portal Lab.

## Данные

- [x] Нативный генератор с seed, размерами сетки, шагом, числом
  размещений и текстур. Быстрый и тяжёлый набор имеют одинаковые
  террейн, ракурс, распределение и идентичности первых размещений.
  Тяжёлый стартовый набор — 1025×1025 семплов при шаге 2 м и
  200 000 размещений. Размеры параметризованы.
- [x] Разрежённые и плотные участки, вода, трава и тени проходят
  те же записи авторинга и cooker. Число повторов базовых мешей
  и реальный объём уникальных текстур указывать отдельно.
  Уникальные детерминированные mip chains создают давление на
  texture budget. Размещения имеют устойчивые ID и разбиты по
  плотности вдоль общего маршрута.

Оба входа созданы генератором `53844787bff7280e937cdbb8f1ada9f0be74ea1d`.
Быстрый корпус является точным префиксом размещений тяжёлого.
Независимая проверка декодировала 1 050 625 семплов terrain и все
200 000 размещений, четыре LOD двух геометрических ресурсов и
960 mip-уровней в 96 уникальных RGBA-цепочках на 134 217 600 B.
Генерация заняла 0,426 и 0,531 с после сборки. Счётчик травы
в оригинальных данных даёт 421 174 номинальных кандидата до фильтров
поверхности, LOD и лимитов страницы.

```powershell
cargo run --release --locked -p mundus-world --example streaming_stress_corpus -- local-data/exterior-stress-5000 --placements 5000
cargo run --release --locked -p mundus-world --example streaming_stress_corpus -- local-data/exterior-stress-200000 --placements 200000
cargo run --release --locked -p mundus-cook -- local-data/exterior-stress-200000/source local-data/exterior-stress-200000/pack
```

Вариант `--alpha-mixed` использует те же координаты и ID размещений,
террейн и маршрут. В каждом блоке из 16 объектов после ориентиров
одно размещение заменяется тонкой панелью. Семь блоков используют
`Mask` с решёткой Alpha Lab, каждый восьмой использует `Blend`.
На 200 000 размещений получается 10 933 маски и 1 561 Blend-панель.

```powershell
cargo run --release --locked -p mundus-world --example streaming_stress_corpus -- local-data/exterior-stress-alpha --placements 200000 --alpha-mixed
cargo run --release --locked -p mundus-cook -- local-data/exterior-stress-alpha/source local-data/exterior-stress-alpha/pack
cargo run --release --locked -p mundus-cook -- --loose local-data/exterior-stress-alpha/source local-data/exterior-stress-alpha/loose
```

### Вариант с анимированными ветками

`--skinned-placements` задаёт точное число замен. `--skinned-mesh`
принимает результат `mundus-cook mesh` с нулевой минимальной Y
в rest pose. Выбранные ветки распределяются по всем участкам маршрута.
Их authored ID, X/Z и поворот сохраняются. Y считается от поверхности.
Террейн, вода, трава, ориентиры и alpha-панели одинаковы
в обоих вариантах.

~~~powershell
cargo +1.99.1 run --release --locked --offline -p mundus-cook -- mesh data/exterior-stress-mesh-sources/wind-bent-branch.json local-data/exterior-branch-v7
cargo +1.99.1 run --release --locked --offline -p mundus-world --example streaming_stress_corpus -- local-data/exterior-v7-alpha --seed 7331 --placements 200000 --alpha-mixed
cargo +1.99.1 run --release --locked --offline -p mundus-world --example streaming_stress_corpus -- local-data/exterior-v7-skin --seed 7331 --placements 200000 --alpha-mixed --skinned-placements 5000 --skinned-mesh local-data/exterior-branch-v7
cargo +1.99.1 run --release --locked --offline -p mundus-cook -- local-data/exterior-v7-alpha/source local-data/exterior-v7-alpha/pack
cargo +1.99.1 run --release --locked --offline -p mundus-cook -- local-data/exterior-v7-skin/source local-data/exterior-v7-skin/pack
~~~

В конфиге `skin.pose_bytes` задаёт логический суммарный резерв
двух палитр (по умолчанию 32 МиБ). Число костей каждого экземпляра
округляется вверх до кратного четырём. `skin.install_budget_us` задаёт
время установки скелетов за Update (по умолчанию 1000 мкс). Последний
начатый скелет устанавливается целиком. Физический размер буферов
Bevy измеряется отдельно.

[Точные команды](../../../artifacts/streamed-skin-corpus-final-82dde34/commands.json) · [Парный замер](SKINNED_LOAD_EVIDENCE.md#потоковая-геометрия-в-обычном-viewer)

## Cook и VFS

| Размещений | Первый pack, с | Repack, с | Cook loose, с | Пик рабочего набора cooker, MiB |
| ---: | ---: | ---: | ---: | ---: |
| 5 000 | 27,237 | 11,819 | 7,542 | 68,95 |
| 200 000 | 32,476 | 9,841 | 6,146 | 112,48 |

Первый pack использовал новые назначения и кэши продуктов. Источники
прочитаны предварительной проверкой, состояние кэша ОС не сбрасывалось.
Оба repack переиспользовали по 9 657 ключей и записали 0 B payload.
Независимая проверка через VFS сравнила все 166 103 176 B и
193 453 324 B cooked pack с соответствующим cooked loose. Сводка,
хеши и шесть журналов лежат в `artifacts/exterior-stress/cook-runs`.
Cooker `F521A14D2179B47647CB480955199F0E2B6B513AB5135C9B476F7412A8930AF3`
собран на исходниках cooker/VFS/World, совпадающих с `5ed3795`.

## Прогоны

Оба прогона используют [один JSON-пресет](../../../config/viewer-exterior-stress.json)
960×600 с 12 MiB для GPU-текстур, 1 MiB для ближнего terrain
и 8 MiB для дальнего. Первый измеряемый пролёт идёт с запада на
восток и обратно с 60/75 м/с. Фиксируются два прохода каждой из
шести плотных зон и номинальные 54,72 с движения.

- [x] Сравнить обычный запуск по процессу до первого GPU-ready с
  отдельным пролётом по подготовленному pack. Flight сейчас читает
  сцену перед запуском, чтобы найти layout, поэтому его старт
  включает это дополнительное чтение.
- [x] До замеров записать исходные хеши, preset и лимиты. Проверить
  число валидных размещений, pack/loose parity, чтения и вытеснение
  mip, geometry/terrain residency, FPS, p95/p99, RAM и GPU.
  PresentMon измеряет обычный release, Tracy — отдельный разбор
  затрат. Первый диагностический проход записан в [отчёте](EXTERIOR_STRESS_EVIDENCE.md).
- [x] Отдельно профилировать CPU-затраты тяжёлого прохода с Tracy.
  На 200 000 размещений p95 texture / geometry Update 12,43 / 13,60 мс.

## Следующее изменение runtime

Сократить полный обход размещений при расчёте спроса. Строить
пространственный индекс bounds при подгрузке сцены. Передавать
видимых кандидатов main и portal одним расчётом проекции в texture
и mesh demand. Сохранять минимальный mip для portal prefetch и
гарантированный грубый LOD для используемого mesh. Применять привязки
при смене резидентного варианта и при допуске объекта. Отдельно
ограничить число ECS-сущностей, одновременно подготовленных при
открытии большого пространства.

Проверить равенство спроса и стабильных placement ID по сравнению с
полным обходом, потом повторить обе нагрузки, покадровой GPU-путь
через портал и выбор либо правку после выгрузки. Отдельно измерить
подготовку первого кадра, спокойную камеру и поворот между плотными
полосами с тем же пресетом. Реальные настройки в JSON остаются частью
повторяемого прогона. Профиль смены LOD разделяет расчёт спроса,
перепривязку Bevy и подробную запись каждой позы.

Оригинальный корпус служит для быстрых итераций, измерений и
регрессий. Приёмка полного Tamriel остаётся в [ACCEPTANCE.md](ACCEPTANCE.md).
