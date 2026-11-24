# Сравнение вложенных уровней леса

На одном и том же участке сравниваются четыре готовых дочерних HLOD и один родитель. Выполнить каждый переход отдельно: 128↔256, 256↔512 и 512↔1024 м. Использовать один обычный собранный pack, бинарник, профиль, разрешение и фиксированное окружение. Плечи A и A2 входят в полосу hysteresis со стороны детей, B со стороны родителя. Режимы `MUNDUS_FOREST_UPPER_DRAW` и `MUNDUS_NODE_PACKET_FIXTURE` относятся к старым диагностическим прогонам.

## Точки на Coastal

Западный корень `1024 [6,1]` уже найден в штатном pack. Его подтверждённые bounds `[[6137.5103,82.23414,1013.97925],[7177.012,317.02753,2058.0376]]` дают начальное удержание сверху в `[6657.26115,4167.02753,1536.008425]` для полосы 3700–4000 м. При проходе снизу ближайшая точка должна оставаться дальше порога дочернего уровня. Для меньших участков в этом корне сначала проверить полные дочерние membership и framing с текущим каталогом. Кандидаты для обхода `512 [12,2]` и `256 [24,4]` пока не являются физически принятой парой.

Второй воспроизводимый набор из прежних нативных прогонов лежит у `x=8576,z=5100`. Там `256 [33,19]` входит в `512 [16,9]`, а тот в `1024 [8,4]`. Исходные ориентиры по высотам для hysteresis и выхода наружу составляют примерно 541/760, 1570/1850 и 4000/4800 м. Записанные AABB, повороты и фактические переходы этих прогонов годятся для выбора маршрута. Их числа stock→proxy не подтверждают сравнение двух соседних HLOD.

Сгенерировать три файла маршрута по одному JSON с `bounds`, `enter_meters` и `exit_meters` из текущего каталога и политики:

```powershell
python tools/verify_forest_nested_capture.py route west-station.json --arm A > A-motion.json
python tools/verify_forest_nested_capture.py route west-station.json --arm B > B-motion.json
python tools/verify_forest_nested_capture.py route west-station.json --arm A2 > A2-motion.json
```

Подать их viewer через `--capture-spawn-fixture` вместе с `--capture-spawn`, `--capture-spawn-wait-terrain` и `--capture-spawn-fixed-environment`. Маршруты короткие и используют разные начальные стороны перехода, затем одинаковые точки и сдвиги камеры. Для допуска нужны фактическое принятие полного состава в каждом плече и общие позы с хотя бы одним замером пересчёта demand. По завершении сохранить кадры, движения через обе границы, возврат при задержке ресурса и отдельный grazing. Приёмка качества дополнительно смотрит силуэт, просветы и устойчивость на этих кадрах.

## Квитанции и редуктор

`python tools/verify_forest_nested_capture.py inventory viewer.stderr.log` читает существующие логи. В отчёте физическая стоимость deferred opaque/mask ограничена указанными scope и render eye. `forest runtime scoped color submitted` имеет app/render eye, app frame, корень, packet, реальные `PhaseCost` и model owners. `forest runtime promoted cut physically emitted` сейчас фиксирует первое принятое отправление. `forest runtime scoped source work` даёт scoped extraction и проверки привязок. `forest main Update visits` относится к комнате. Отсутствие исходной работы по одному footprint нельзя вывести из нулей этих общих строк.

`python tools/verify_forest_nested_capture.py compare case.json` принимает JSON c `pins` (`binary`, `pack`, `config` SHA-256), `footprint` (`[метры,x,z]`) и `arms` (`A`, `B`, `A2`). Каждое плечо задаёт `view` (`main` или `reflected`), путь `capture` к JSONL и включительные `frames` в виде пары либо списка непересекающихся пар.

Каждая нормализованная квитанция должна происходить из регистрации с совпадающим `app_frame`, `submitted_frame`, `gpu_submission`, `camera` и `render_eye`. Она содержит `view`, `pins`, `footprint`, `complete_submission`, `submitted_tiles`, `pose` (отпечаток положения, поворота и нежиттерованной проекции) и `coverage` (отпечаток одинаковых упорядоченных авторских ID и поз в выбранном участке).

- `phases` хранит физические `draws` и `indices` для opaque/mask prepass, deferred и forward. Треугольники цветовых фаз считаются из индексов, prepass показан отдельно.
- `covered_cpu` и `representative_cpu` хранят фактические посещения в `demand`, `visibility`, `extraction`, `specialization` и `queue` внутри того же footprint. `demand_rebuilt` подтверждает измерение пересчёта. Эти числа являются посещениями, времена CPU измеряются отдельно.
- `alpha` хранит scoped `invocations` и `visible_pixels` для каждого реально исполненного основного masked пути `deferred` и `forward`. Формат оставляет пустой путь пустым. Старая проба всего deferred-кадра полезна отдельно, если в исходном участке были forward-команды.

`python tools/verify_forest_nested_capture.py cross case.json` проверяет `capture`, `pins`, `footprint`, `frames`, `main_width` и `reflected_width`. Зеркальная строка дополнительно несёт `link` с `receiver`, `capture`, `generation`, `gpu_submission` и положительным `sampled` на той же отправке. Требуется участок с видимой водой, где принимающая камера действительно использует этот отражённый проход. Один только West hold может не иметь такого вклада. Пара обычных и отражённых строк показывает независимый выбор уровней. Для количественного A/B каждую камеру сравнивают с её собственным контролем.

Для полного `compare` ещё нужны непрерывные физические квитанции promoted cut, привязка счётчиков covered/representative к одному footprint и scoped alpha для выбранных путей. Для `cross` нужна присоединённая квитанция водного сэмплирования. Текущий `inventory` сохраняет доступные результаты без замены недостающих измерений.
