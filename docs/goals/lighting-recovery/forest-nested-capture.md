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

## Запись обходов CPU

Задать `MUNDUS_FOREST_FOOTPRINT_CPU=1024:6:1` для выбранной ширины и координат и `MUNDUS_FOREST_MAIN_RECEIPTS=1` для регистрации renderer receipt. Команда `python tools/verify_forest_nested_capture.py cpu viewer.stderr.log` извлекает JSONL, сохраняя номер кадра и стадию.

Стадия `demand` показывает размеры исходного и взятого индексов и фактические вызовы вычисления проекции границ. Стадия `binding` считает посещённые draw в отдельной цветовой ветке и общие привязки, в том числе для теней. Стадия `update` отмечает кадры без пересчёта спроса. При отзыве в том же Update сохраняются обе реально выполненные попытки с их ревизиями. Размер страницы остаётся 256 м даже при запросе объекта 128 м. `measurement_cell` задаёт измеренную единицу, `leaf_mask` перечисляет покрытые листья страницы в авторском порядке, а `applied` указывает использованный packet и предыдущую подтверждённую отправку. Страница без указанного `applied` остаётся одним целым исходным измерением.

Стадия `render_admission` привязана к app/render eye и текущей физической отправке packet. Счётчики относятся к целому `scope_root`, а `proxy_tiles` показывает, какая его часть замещена. Source extraction, проверки привязок, staging и восстановление имеют собственные поля. Эти значения не являются измерением specialization или очереди. Сопоставлять узкий участок с широким корнем можно только по фактически совпавшему набору покрытия и явно соответствующей стадии.

Вложенная квитанция `visibility` берётся из реально выполненной проверки той же камеры и из того же extract. Отдельно записываются выбранный список, локальный остаток, подготавливаемые представители и исходные кандидаты за пределами объявленных scope камеры. `denied` считает запрошенные IDs, которые не вернулись из CPU query, и не включает проверенные кандидаты, отсечённые плоскостями. Позднее восстановление при extraction записывается отдельно в `recovery_candidates` и `full_eye_recheck`.

Поле `visibility.update_frame` хранит номер Update из того же extract. К нему привязываются строки `update`, `demand` и `binding` по их `app_frame` и камере. Внешний `app_frame` соответствует уже извлечённому renderer receipt. Сохранённые значения учитывают смену счётчика между Update и Extract.

## Изолированная калибровка alpha-mask

Для первого Coastal измерения взять одну населённую 128 м ячейку из проверенного `256 [33,19]`, например `128 [66,39]` после сверки её текущих crown/trunk membership. Начальная точка для прямого вида сверху имеет `x=8512,z=5056` и высоту около 400 м над верхом её реальных bounds. Она лежит в полосе 128 м, если текущие bounds и поля видимости это подтверждают. Снять отдельный вид с теми же положением и проекцией на полном обычном Coastal pack. Это контекстный кадр.

Для измерительного повтора собрать одно частное калибровочное размещение из тех же авторских записей. В точной ячейке оставить весь подтверждённый forest source, его геометрию, alpha cutoff, текстуры и позы. Из остальной сцены убрать только другие целевые forest группы и посторонние masked размещения, сохраняя пригодные opaque фон и terrain. Собрать placement pages и forest geometry один раз для обоих плеч. Для 256/512/1024 аналогично изолируется полный выбранный родитель. Сохранять исходный room transform и camera projection. Калибровочный pack показывает фактические invocations и passing-пиксели раннего G-buffer с этим фоном. Время кадра, взаимное заслонение независимых крон и видимость в полном pack требуют собственного измерения.

Для Coastal v2 калибровку `128 [66,39]` подготавливает `tools/prepare_coastal_forest_alpha.py`. При сверке исходной сцены с двумя shards страницы `256 [33,19]` получены 219 авторских крон и 219 стволов. У крон четырёх пород cutoff 0.45. Записаны точные ID и позы, BLAKE3 геометрии и исходных текстур, хеш исходной сцены и отдельный набор настроек без профилирования GPU. Общая конечная позиция камеры сверху — `[8512.373046875, 512.2996826171875, 5056.00927734375]`. Маршрут проходит внутри комнаты. Диагностическая копия сохраняет terrain и opaque окружение. Из неё исключены остальные деревья, сторонние masked размещения и grass patches.

Для повторной подготовки из опубликованного комплекта `ordinary-coastal-v2-provenance-01` использовать новый каталог:

```powershell
$evidence = 'F:/MundusEngine/artifacts/lighting/recovery'
$v2 = "$evidence/ordinary-coastal-v2-provenance-01"
$case = "$evidence/coastal-alpha-calibration-v2-66-39"
cargo build --locked --release -p mundus-cook --example forest_alpha_fixture
python -B tools/prepare_coastal_forest_alpha.py prepare --v2 $v2 --case $case --utility target/release/examples/forest_alpha_fixture.exe --config config/viewer-coastal-continental.json
& "$v2/mundus-cook.exe" --placement-pages --authoring-provenance "$case/authoring" "$case/pack"
```

Последняя команда собирает один калибровочный pack на все три плеча. Файл `case.json` фиксирует argv и отпечатки входов. Использовать `binary.json` сборки с физической квитанцией scoped alpha из `f0e2c788` или её потомка. Команда без `--execute` выводит argv и окружение. Для отдельного контекстного кадра и двух разведочных повторов:

```powershell
python -B tools/prepare_coastal_forest_alpha.py launch --case $case --binary-pin $binary --arm context --execute
python -B tools/prepare_coastal_forest_alpha.py launch --case $case --binary-pin $binary --arm scout-stock --execute
python -B tools/prepare_coastal_forest_alpha.py launch --case $case --binary-pin $binary --arm scout-hlod --execute
```

Плечо `context` запускает только неизменённый полный v2 pack. Остальные запускают только калибровочный pack. В разведочных логах выбрать кадры устойчивого удержания с положительными квитанциями `scoped_stock` для A/A2 и `render_admission` для B. Передать их как `--frames app:...` при запуске `--arm A`, `--arm B` и `--arm A2`. Абсолютные номера кадров могут сдвигаться при повторном запуске. При промахе использовать новый общий `--run NAME` и проверенные кадры. После трёх прогонов выполнить `python -B tools/prepare_coastal_forest_alpha.py reduce --case $case` с тем же `--run`, если он задан. Редуктор сверит зарегистрированные кадры, камеры, footprint и фактические пути отрисовки.

На удержании сначала найти точные спокойные кадры с `MUNDUS_FOREST_MAIN_RECEIPTS=1` и `MUNDUS_FOREST_FOOTPRINT_CPU=128:66:39`. Для калибровочных повторов включить `MUNDUS_ALPHA_MASK_FOOTPRINT=1` и `MUNDUS_ALPHA_MASK_SAMPLES=app:FRAME,FRAME`. В A и A2 использовать `MUNDUS_FOREST_FOOTPRINT_STOCK_ONLY=main`, в B обычный принятый HLOD. При `--capture-spawn <ARM>/capture.png` квитанция `main-alpha-mask-proof.json` сохраняется в папке кадра. Снимать GPU timing отдельным прогоном.

`python tools/verify_forest_scoped_alpha.py case.json` принимает `footprint` (`[метры,x,z]`), общие SHA-256 `pins` (`binary`, `pack`, `config`) и три `arms` (`A`, `B`, `A2`). Каждое плечо указывает собственные `pins`, пути `probe` и `log` относительно файла. Редуктор проверяет идентичность позы, проекции и viewport. В каждом кадре он связывает фактические ранние deferred fragment invocations и уникальные passing-пиксели с подготовленными direct draw IDs и физически отправленным stock или HLOD scope. Неопознанный кандидат, слитый multi-entity batch, неполное покрытие, чужой draw или несовпадающий кадр останавливают редукцию.

Если на выбранном участке реально есть forward masked команды, deferred результат не закрывает его целиком. Нужен независимый счётчик вокруг `alpha_mask_phase.render` в `main_opaque_pass_3d_node` и проходящий marker именно выбранных forward-фрагментов, проверенный относительно физической глубины. Текущий редуктор требует ноль физических forward-команд для этой калибровки.

## Штатная отрисовка того же участка

Для контрольного удержания задать `MUNDUS_FOREST_FOOTPRINT_STOCK_ONLY=main` или `reflected` вместе с `MUNDUS_FOREST_FOOTPRINT_CPU` и использовать тот же pack, настройки и позу. Флаг оставляет исходные команды у выбранной камеры, если весь подготовленный набор proxy tiles попадает в заданный участок. Другая камера и остальные участки выполняют обычный отбор. `scoped_stock` записывается после физического прохода, когда сумма измеренных deferred-команд совпадает с полным подготовленным видимым набором. В записи отдельно присутствуют реальные индексы stock и расчётная стоимость подготовленного proxy. Сопоставлять её нужно с положительной `forest runtime scoped color submitted` той же камеры и `render_admission` с тем же набором proxy tiles. Сбор контрольной строки оставляет подготовку кандидата включённой. Сравнивать по ней время CPU всего кадра нельзя.

## Панорама одного кадра

В штатном прогоне `--capture-spawn panorama.png` задать `MUNDUS_FOREST_PANORAMA_CENSUS=1`. Рядом с PNG сохраняется `panorama.forest-census.json`. Файл связывает идентификатор снимка, app frame, render eye, отправку основного графа и следующую отправку копии снимка в той же очереди.

`python -B tools/verify_forest_panorama.py panorama.png` сверяет BLAKE3 с байтами PNG и группирует фактически выполненные direct indexed draw-команды основного вида по обычным уровням геометрии и физическим HLOD tiles. Для редуктора нужен пакет `blake3` в используемом окружении Python. Для исходных мешей уровень определяется по реально привязанному asset ID после подстановки, для HLOD по текущему представителю и координатам tile. Принятая promotion заменяет incumbent в этой записи. Число треугольников учитывает размер диапазона экземпляров. Early prepass, deferred и forward показаны отдельно, в том числе opaque и mask. Пустой цветовой уровень отмечается явно. Квитанция описывает отправленную геометрию и не измеряет, сколько её треугольников прошло тест глубины.
