# Состояние задачи освещения

COORDINATOR MODE ACTIVE (this session only; workers do not inherit it)
Skill: F:/MundusEngine/.agents/skills/coordinator-mode/SKILL.md
Journal: F:/MundusEngine/docs/goals/lighting/STATE.md
Executors: GPT-6.2 Sol / medium or high, Astra / high or xhigh
After any compaction, reset or resume: reread the skill and the journal before anything else.

## Исходная точка

23 ноября 2026 года. Локальный `goal/engine-foundation` и GitHub `main`
на `ce24733baeac026934d1059a3d538e6c616e4ed1`. База общих code-патчей
`616924e`. Проверили, что 16 коммитов к `ce24733` добавляют только
`STATE.md` и `BOUNDED_GI_AND_REFLECTIONS.md`. В тексте этих файлов
описаны измерения экспериментального кода. Сохраняем каталог исходного
аудита и локальные материалы. Основная ветка GitHub остаётся контрольным
источником до отдельной публикации.

Критерий — полный ledger и качество пакета по
[BUDGETS_RU.md](BUDGETS_RU.md), включая p95 ≤4,50 мс и p99 ≤6,00 мс GPU
в Balanced и ≤6,00 мс на каждом кадре с обновлением. Whole-frame данные
храним для контроля регрессий. Отдельно принимаем Balanced, Hybrid,
RT Quality, edited data round trip, движение, порталы и память.

## Порядок интеграции и проверки

1. Рабочий предок — `ce24733`. Первыми переносим удержание корректного
   поля, статистику фактических GPU timestamps, bounded prewarm и
   исправление snapshot владельца травы. Разрешаем только зависимости,
   которые нужны выбранному патчу. Отдельно переносим совместимый
   опциональный C3, профиль фиксированной камеры, reset DLAA и
   измерители для их native проверки. Каскад проверяем на одной сборке
   в трёх режимах с оригинальной геометрией, paired и paired с новой
   привязкой, затем на движении/смене LOD и вида.
2. Измерительный путь. Вложенные зоны учитываем по GPU timestamps и
   id submission/очереди. На первом вертикальном срезе включаем реальные
   lightprobe compute за пределами графа. Сохраняем идентификаторы
   кадра, границы, timing validity и evidence для AS, copies и выданных,
   потерянных и завершённых jobs. Перенос работы в другую очередь
   должен отражаться в стоимости выбранного кадра. Известный контроль —
   пять `lightprobe_*` зон с GPU union p95 0,650240 мс, отсутствующих
   внутри старой зоны Graph.
3. После общего контрольного release раздельно сравниваем тени,
   ABA профиль contact/VBAO, поле GI и shared AS, water/planar/probes,
   участвующие объёмы, настройки и сохранение в редакторе. Границы
   общих ресурсов и подсчёт затрат согласует координатор. Native
   измерения последовательны при свободном GPU. Чужие профили
   качества и аппаратные тайминги используются как подсказка.

## Интеграция в рабочую ветку

Первую release-сборку для проверки начали на `cf3c9c8`.
Импорт под `-x` сохраняет происхождение исходных патчей.
`git cherry -v` против этого коммита перепроверен для 13 веток.
Сырые patch receipts в
[branch-patch-equivalence.json](../../../artifacts/lighting/integration-base/branch-patch-equivalence.json).

| Эксперимент | Состояние на рабочей базе | Следующая проверка и решение |
|---|---|---|
| `c190048`, `f425b6e` | Шесть RTGI/grass переносов patch-equivalent, `821f8ab`–`ccb3fcb`. Удержание поля, адаптивная калибровка, prewarm, причины отзыва, snapshot владельца | Включение соответствующих опций требует matched native. Useful-lit receiver, age, alpha и AS/RTGI ledger открыты. Deferred Hi-Z, MDI и bulk не являются зависимостью выбранного C3 и не вошли в этот перенос |
| `1a8ffc6` | Парная геометрия `9a3b584`, proof `56944b5` и исправления свидетеля, compatible binding `cf3c9c8`. Адаптировано к штатному direct draw без приватного deferred command batching. Опции остаются явными | На одном binary A/A и три arms, одинаковые D32 и draw counts, учёт реальных pipeline sets. Потом matched motion/LOD, portal и бюджет теней |
| `fd47f48`, `229a15b`, `52b2c31` | Перенесены как `26e1d42`, `4d571ee`, `7850c39`. Есть raw pass rows, reset и воспроизводимые ракурсы | Отдельно покрыть environment map и RTGI submissions, не переопределять прежнюю зону Graph |
| `6d1dabc`, `c45844c`, `62a0ad3` | CPU листья связаны, их общая база частично эквивалентна. Флаги CPU reuse в рабочую базу не внесены | Приоритет — overhead самой lighting stage. Существующая A/B матрица не даёт устойчивого выигрыша показа |
| `5fe6126` | Retention/adaptive patch-equivalent. Два HDR/witness патча отдельные | Переносим для проверки реального linear-HDR вклада с актуальной generation |
| `d975eb0` | Отличающийся receiver-first диагностический лист остаётся отдельным | Требует измерения current support и отдельного private fill/public validated ресурса для безопасной ранней публикации |
| `fbede27` | Три неэквивалентных commit; пока fixture | Проверить clipping, состав слоёв, offscreen demand, current/fallback, цена вспомогательного view |
| `5b0672c` | Отдельный G-buffer fixture, не входит в lighting | Compilation/цвет/depth/normal/motion parity до решения за пределами критического пути освещения |
| `e05b526`, `ed6ea4d` | Patch-equivalent в базовой ветке | Не переигрываем. Mimalloc остаётся opt-in |
| `224adc8` | Неэквивалентный parallel skin эксперимент | Повторные A/B показывали ухудшение хвостов. Для RT-skinned correct coverage потребуется отдельный кейс |

Изучена [документация PresentMon 2.6.0](https://github.com/GameTechDev/PresentMon/blob/v2.6.0/README-ConsoleApplication.md).
Физические интервалы QPC остаются проверкой показа. Для GPU ledger
нужны timestamps и реальные границы выдачи команды.
Разметку `lightprobe_*` проверяем относительно известного архивного
union и реального текущего submission. `lighting_ledger` работает от
`26e1d42` в `.worktrees/geometry-runtime`, владеет render diagnostics
и редьюсером. Сдача требует контроля неизвестных/лишних submissions.

Первая интеграция AO проверит vendored VBAO и contact shadows на
существующем depth пути. [Первичный источник VBAO](https://cdrinmatane.github.io/posts/ssaovb-code/)
трактует толщину как занятый набор секторов среза, что помогает с
тонкими поверхностями. Проверяем terrain, тонкие края с движением,
alpha-mask, раздельные AO/contact controls, линейный indirect и
стоимость на нативном DLAA. `lighting_ao` работает от `cf3c9c8`
в `.worktrees/terrain-flight`. Выбор качества и default зависят
от замера. `shadow_pipeline` готовит трёхрежимный native harness
под `artifacts/lighting/integration-base/c3`.

Фокусированный standalone тест двух состояний C3 прошёл.
[Лог](../../../artifacts/lighting/integration-base/c3-state-tests.log)

Первая release-сборка дошла до viewer и выявила отсутствующий метод
обхода штатных direct batches в свидетеле C3. `ea9f33d` переносит
только read-only visitor с исторической ветки. Повторная release-сборка
DLAA прошла за 6:43. Исходный commit `ea9f33d`, tree `04efd494`,
бинарник SHA-256 `80f57dda2c28d536d0f5e7efb8b26fecc22d03279868551efbcc9c609a07e8c6`.
[Пин сборки и SDK](../../../artifacts/lighting/integration-base/binary.json).

Нативный `A/A/B/C` прошёл на RTX 4070, Vulkan, 3440×1440 native
DLAA и 120 Гц. Все 4 194 304 слова D32 совпали между arms и с
историческим oracle. Каждый запуск дал 45 042 идентичности кастеров
и 32 964 вызова отрисовки. B/C дали 3 820 парных вызовов и убрали
9 580 792 входных треугольника. Физические привязки A/A/B/C —
5/5/7 645/7. Оба отпечатка порядка меняются и в контроле A/A.
[Нативное доказательство](../../../artifacts/lighting/integration-base/c3/native-proof.json).
Проверка неподвижной камеры пройдена. Восемь `passes` по порядку
`AAABCCBA` записали сырые тайминги. PresentMon во всех прогонах
сообщил о старте и завершился кодом 0, но не создал CSV. Историческая
удачная серия содержала то же предупреждение о правах. Редьюсер
показа отклонил этот срез. Связанные GPU-отсчёты можно проверять
отдельно по foreground brackets из `process.csv`. Матрица `ordinary`
не стартовала. Коммит `6acce33` восстанавливает измерительную
границу непосредственно перед Submit, нужную для её CPU-метрики.
Движение, смена LOD, порталы и бюджеты теней ещё требуют проверки.

В валидных foreground-строках `passes` парная геометрия снизила
p95 C3 на 1,168 и 1,556 мс в двух порядках. Контроль A/A отличался
на 0,401 мс. Дополнительная отложенная привязка повысила p95 C3
на 0,240/0,416 мс и p95 GPU Graph на 0,732/0,771 мс. Пока оставляем
эту опцию экспериментальной. Штатная и парная геометрия при одной
матрице сохраняют один и тот же D32. В парном B физические C0–C3
занимают в сумме p95 16,94–17,14 мс. C2 самостоятельно стоит
5,66–5,83 мс, поэтому план оптимизации должен охватывать C2 и C3.
Это стоимость только draw-проходов солнца на одном виде, без
повторного суммирования вложенного таймера. Бюджет теней 1,60 мс
для этого профиля пока не достигнут.
[Статистика C3](../../../artifacts/lighting/integration-base/c3/native-passes-engine-only.json) ·
[Стоимость четырёх каскадов](../../../artifacts/lighting/integration-base/c3/native-sun-cascade-cost.json).

Редьюсер `71e57b2` воспроизвёл для двух исторических серий p95
0,650240 мс. Все 1 375 измеренных lightprobe-интервалов заканчивались
до Graph. Отнесение к реальным submissions предстоит проверить
новой нативной серией.

`347b567` переносит `71e57b2` в рабочую ветку. `81cc104` и `5c8c821`
переносят `27e3279` и `263d879`: типизированные AO и короткие contact
shadows главного вида, однократный terrain AO в diffuse ambient и
contact через видимость солнца. `b69044b` переносит `bce68e3`:
оптическая проверка HDR требует привязки именно текущего проба.
Фокусированные проверки редьюсера GI прошли на синтетических строках
с контролями. Native DLAA release `6acce33` собрался за 6:57,
SHA-256 `685d15e047377d6e658f4a6c0f11d9deaabfb3a016f00b913b39ef752182e88d`.
[Пин](../../../artifacts/lighting/integration-base/release-6acce3304440b1bb708054e006c89b81e7e4a597/binary.json).

Первый нативный cost/both подтвердил 365 отдельных `RenderQueue`
submissions и 1 632 относящихся к ним интервала lightprobe. Все
сопоставленные интервалы закончились раньше GPU Graph. p95 фильтра
по 339 строкам с рабочими интервалами, включая старт, 0,879616 мс.
Четыре raw recorder записи остались незавершёнными к выходу и
отмечены `unobserved`. Это не полный lighting ledger.
[Проверка](../../../artifacts/lighting/ao-contact/cost-both-261123-024853-236/environment-ledger-verification.json).

Пять native cost прогонов AO/contact и четыре наземных снимка
закончились. VBAO low p95 0,364 мс, добавочный forward/normals
prepass +0,174–0,176 мс. Видимый нижний предел около 0,54 мс до
разрешения, выше доли 0,45 мс. Contact встроен в shading; шум
контроля и отсутствие своего интервала не позволяют подтвердить
0,15 мс по дельте. В contact и both есть диагональная тёмная полоса
на открытом склоне и затемнение у края. Contact-only затронул
170 306 пикселей по порогу более двух кодов яркости. Это провал
качества. Эффекты остаются opt-in. Идёт разбор самопересечения
terrain, глубины, slope и экранной границы.
[Отчёт AO/contact](../../../artifacts/lighting/ao-contact/report.json).

Четыре native HDR capture на `6acce33` вышли штатно. Редьюсер
квалифицировал 2/3/2/2 пары основного и контрольного пикселей,
но не нашёл общих фаз для сравнения. Полезный HDR-вклад не доказан.
Сохраняем все контролируемые равенства и исправляем сбор фаз до
выхода capture, отдельно от alpha-path.
[HDR comparison](../../../artifacts/lighting/gi/hdr-6acce33-261123-025335-581/comparison.json).

Работа параллельно на отдельных ветках. `shadow_pipeline` проверяет
мировые sun-aligned tiles для сертифицированных rigid/alpha casters,
с актуальным dynamic overlay. У прототипа целого слоя только
437/3 310 движущихся строк прошли предварительные gates, а худший
полный refresh превышал бюджет кадра. В `3a4972f` headless replay
3 310 строк дал для 128² p95 144 активных тайла, p95 0 новых тайлов
относительно предыдущей строки, максимум 154 активных (9,625 MiB
D32). На резком повороте понадобилось 100 из 130 тайлов, которых
не было в предыдущем footprint. Это геометрическая оценка без
измерения допущенных pages, реальных обновлений и misses.
Следующая работа — консервативное admission/invalidation из
placement pages и bounded тайлы обновления. `lighting_ledger`
проверяет reuse cubemap/filter для одного доказанного atmosphere
writer и полного совпадения входов, ресурсов и publication.
`lighting_gi` добавляет узкий alpha-aware candidate путь с сохранением
unknown при неоднозначном mip/coverage. `lighting_ao` устраняет
повторное AO в кастомном Wilderness forward и добавляет directional
contact с сохранением prepass. Готовы четыре парные конфигурации AO
и contact из одного замера `passes-A` плюс контроль с земли.
[Команды](../../../artifacts/lighting/ao-contact/README.md).
`lighting_reflections` подготовил `37e4c97`: композиция SSR/planar
и отражённый LOD demand общей океанской плоскости. WESL проверен
через ShaderCache/Naga в восьми permutations. Требуются Cargo,
24 headless проверки и нативная серия.
`lighting_volumetrics` подключает существующий depth/CSM туман с
раздельной специализацией только для солнца и учётом настоящей границы
каскада. Сборки и GPU-прогоны исполнителей ждут общего слота.

`6249923` добавляет exact reuse для одного владельца атмосферы,
с сохранением порядка capture/filter и подтверждением очереди.
При движении точный ключ меняется. Узкое место архива — diffuse
convolution p95 0,414 мс до остального фильтра и LUT. По
[Ramamoorthi и Hanrahan](https://www-graphics.stanford.edu/papers/envmap/envmap.pdf),
интеграл diffuse можно оценить через девять низкочастотных SH.
Следующий кандидат сохраняет исходный куб и выход diffuse карты,
заменяя избыточный cosine sampling на проекцию с весами solid angle
и реконструкцию с существующей нормировкой E/π. Ошибка горизонта,
солнца 5°, цвет и свежесть сравниваются с исходной фильтрацией. Метод
не заменяет specular и не доказывает бюджет без нативного замера.

В рабочую ветку перенесены opt-in fog `9f3752f` из `c935b56`,
HDR SSR/planar mirror и контроли `82a9099`/`5e1dc85`/`61620eb`
из `37e4c97`/`7059bf2`/`de5f665`, exact atmosphere reuse `e7de4f6`
из `6249923`. Исходные шейдеры отдельно проверены исполнителями
через WESL/Naga. Сборка этих перенесённых срезов и native fixture
ещё требуются. Следующий fog-кандидат использует буфер половинного
разрешения с near reverse-Z и полноразмерное depth-aware восстановление.
Полноэкранный reference не знает глубину прозрачной воды, что
остаётся отдельно открытым. Для отражений проверяем 26 headless
контролей, затем изолируем стоимость вспомогательной камеры и её
теней от самого чтения текстуры. `lighting_reflections` начал
отдельный worktree настроек/редактора на основе `6acce33`.

`80a726c` перенёс `0dec04f`. Узкая RT alpha ветка допускает
hardware candidate только для точной видимой привязки rigid LOD0,
UV0, mip chain, собственного неизменённого изображения и cutoff.
Сомнительные mip/LOD/сторона остаются unknown. Naga/SPIR-V и
метаданные тестовой сборки пройдены исполнителем. Нужны нативный
positive/negative cutout и стоимость на движении. Текущий общий
release будет собран с fog, reflections, reuse и RT alpha вместе.

`d04d551` в отдельном shadow worktree добавляет admission по
времени и staging bytes. Воспроизвели VFS и реальные события
archived texture bind/evict. Поворотный footprint из 130 тайлов
касается 1 424 страниц. 162 изменения alpha texture дают 110 484
отзыва страницы. Для production staging рассматриваем стабильный
проверяемый alpha mip tail с собственным working-set бюджетом.
В этом тесте не было GPU submissions. Точные cast receipts и
калибровка стоимости нужны до подключения физического depth.

Для передачи подтверждены оба архива от 23 ноября. Отдельный
[пакет сцены](../../../artifacts/handoffs/coastal-continental-scene-2026-11-23.zip)
содержит шесть оригинальных захватов и подсчёт 249 108 объектов,
484 108 размещений мешей, 12 270 участков травы и одной воды. Все
17 хешей манифеста совпали. Два стационарных кадра совпадают побитово
с соответствующими файлами [основного отчёта](../../../artifacts/handoffs/mundus-performance-2026-11-23.zip).

## Нативная проверка общей сборки 6285304

`0e729e8` исправил видимость точки подключения воды и запуск примера
отражений в DLAA-сборке. Сам headless-пример отключает только DLSS init.
В `9a859ea`–`6285304` вошли отбрасывание плоскости получателя коротких
теней, ожидание HDR-фаз, diffuse SH2, половинное разрешение тумана
с учётом глубины и сохранение настроек освещения через VFS.
[Исходный commit, бинарник и SHA-256](../../../artifacts/lighting/integration-base/release-628530478f16ae1243b615935a7cb190feb23473/binary.json).

На RTX 4070 Vulkan пройдены 26 headless-проверок отражений и
записаны 52 кадра. На перекрывающемся контрольном участке гибрид
выбирает SSR с тем же RGB, а отдельный вид проходит собственные
проверки буфера. В стационарном морском ракурсе 3440×1440 p95 GPU
Graph для environment/SSR/planar/hybrid составил
4,349/5,328/10,922/11,833 мс. Экспорт planar занимает 0,018 мс.
Остальную стоимость вспомогательного вида ещё нужно атрибутировать.
[Headless](../../../artifacts/lighting/reflections/native-6285304-261123-031247-300/run.log) ·
[Стационарные прогоны, скрипты и интервалы](../../../artifacts/lighting/integration-base/native-6285304/standing-report.json).

В долине p95 pre-Graph фильтра среды снизился с 0,876 до 0,274 мс
на SH2. Exact reuse на 109 валидных готовых кадрах подтвердил
отсутствие повторного capture/filter. LUT всё ещё стоит 0,268 мс.
Требуется нативная проверка SH2 на том же входном HDR-кубе при
высоте солнца 5°. Туман full/half стоит 0,916/0,386 мс. Измеренная
по каждому кадру часть пакета атмосфера + туман в этих arms
занимает p95 2,064/1,527 мс. Доля 0,40 мс пока не достигнута.
В контроле с крышей обе версии сохранили разницу между освещённым
и затенённым объёмом. Удаление крыши убрало разницу. Проверка
согласования с прозрачной водой и локальным светом открыта.
[Контроль крыши](../../../artifacts/lighting/integration-base/native-6285304/fog-witness-261123-031647-933/comparison.json).

В четырёх HDR-запусках GI получены восемь общих фаз и по десять
квалифицированных пар. Контрольный пиксель совпал, повторяемый
вклад в пяти фазах составил 0,000122 в одном или двух каналах,
в трёх фазах получен ноль. Строгая проверка завершилась кодом 1.
Нужен оптический контроль с заведомо измеримым переносом света
и проверкой актуального состояния геометрии и поля.
[Сравнение до DLAA](../../../artifacts/lighting/gi/hdr-6285304-261123-031814-693/comparison.json).

В наземном сравнении contact-only число пикселей с потемнением
более двух кодов яркости снизилось со 170 306 до 45 686 из 691 200.
Нужен разбор остаточного затемнения и нативная проверка тени от
отдельного препятствия. Предыдущий AO cost по объединённым
интервалам VBAO и дополнительному forward prepass составляет
0,538–0,540 мс p95 до применения AO. Half VBAO остаётся кандидатом
до проверки шейдеров, реконструкции и стоимости на GPU.
[Наземная пара](../../../artifacts/lighting/ao-contact/receiver-plane-6285304-261123-031913-809/comparison.json).

Пересчёт двух открытых участков показал ноль из 288 670 пикселей
с потемнением более двух кодов против 108 839 ранее. В остальной
части кадра нужны отдельные контроли геометрии. Для этого подготовлен
оптический witness с плоским склоном, тонкой сплошной преградой,
отверстиями alpha и внеэкранной преградой.
[Области проверки](../../../artifacts/lighting/ao-contact/receiver-plane-6285304-261123-031913-809/residual-regions.json) ·
[Геометрия и условия](../../../artifacts/lighting/ao-contact/contact-witness/README.md).

## Сборка 27f97fa и следующий нативный слот

- `816cbab` добавляет GPU spans BLAS, TLAS, trace, передачи и
  retirement с доказательством queue/submission/job. Независимый
  редьюсер проверяет union каждого подтверждённого submission и
  явно обозначает отсутствующие данные. Для direct uploads пока
  есть только байты. Нужен нативный контроль с активными jobs и
  полное покрытие памяти и CPU.
- `1c2fe67` захватывает один и тот же входной cubemap, diffuse и
  все GGX mips на границе фильтра. Для A/B подготовлен VFS override
  солнца 5°; положение камеры подтверждено над водой.
- `44b894d` и `4be261f` добавляют половинное вычисление VBAO и
  реконструкцию по полноразмерным depth/normal. `27f97fa` заносит
  этот выбор в сохраняемый профиль редактора. Реализация включается
  явно, до приёмки профиля пределы остаются прежними.
- `024c4f1` использует для GI только принятую редактором геометрию,
  позы и ревизии. Изменение brush/placement отзывает старый atlas.
  Полный тест с аппаратным trace и редакторским циклом ещё нужен.
- `f4eb3fd`, `0f802f1`, `4364e54` добавляют модель footprint,
  admission страниц и изолированную GPU проверку D32 для shadow tiles.
  Они ещё не меняют shadow sampling главного renderer.

Совместная release-сборка viewer и `c3_tile_stage` прошла за 6:56.
Проверки CPU half-VBAO и contact, тесты SH2 и RTGI-редьюсеров прошли.
Запущены последовательно D32 fixture, optical SH2 A/B,
стационарный full/half VBAO и отдельный contact witness.
[Пин и команда сборки](../../../artifacts/lighting/integration-base/release-27f97facdd6d5418633d01f1dedad7ea053b4b51/binary.json) ·
[Команды native-проверок](../../../artifacts/lighting/integration-base/release-27f97facdd6d5418633d01f1dedad7ea053b4b51/verify-native.ps1).

На 27f97fa контактная тень прошла девять нативных захватов
960×720 с DLAA и контроли геометрии. Потемнели 386 из 386
зарегистрированных пикселей сплошной преграды и 142 из 142
сплошных пикселей alpha-маски, 0 из 153 пикселей отверстий,
0 из 556 682 пикселей плоского склона и 0 из 52 пикселей
отдельного внеэкранного отрицательного контроля. Измеримая
атрибуция всей стоимости contact и стабильность в движении открыты.
Проверяющие скрипты вошли в `bdb96ae`.
[Отчёт, кадры и хеш выпуска](../../../artifacts/lighting/ao-contact/contact-witness/report.json).

Шесть запусков AO off/full/full/half/half/full дали 107–110
сопоставленных foreground-кадров на arm. p95 `ssao` снизился с
0,371–0,373 до 0,241 мс. Evaluation 0,216 → 0,069 мс,
resolve 0,099–0,100 → 0,117 мс. Прибавка p95 объединения
`ssao` и forward prepass к AO-off снизилась с 0,543–0,557 до
0,412–0,426 мс. Это пока до полной атрибуции применения и до
визуальной проверки тонких границ и движения. Обычные Graph
spans проверяются по общим serial, единице времени и вложению
в интервал подтверждённой выдачи; отдельные tracked spans требуют
собственную сверку queue/submission. Независимый RTGI-редьюсер
подтвердил 361–364 idle-строк и отметил четыре неполных строки
на arm. Запрошенный RTGI на этом ракурсе ожидал подтверждения
страниц и террейна, измеренных trace jobs нет.
[Повторяемые интервалы AO](../../../artifacts/lighting/integration-base/release-27f97facdd6d5418633d01f1dedad7ea053b4b51/ao-report.json).

Первая пара cosine/SH2 дала побитово одинаковый source и восемь
specular mip-уровней. Фактическая высота солнца 21,768°, потому что
переопределён был raw scene, а paged runtime брал солнце из cooked
index. `257148a` добавляет строгую проверку заявленного угла в
зарегистрированном и нормализованном векторе света. Исправленный
overlay переопределяет обе записи. VFS round-trip проверил 5,0000002°
и неизменные 1 480 описателей страниц. Требуется нативный повтор.
[Фактическая пара 21,768°](../../../artifacts/lighting/integration-base/release-27f97facdd6d5418633d01f1dedad7ea053b4b51/atmosphere-registered-5deg.json) ·
[Новые входы 5°](../../../artifacts/lighting/atmosphere/registered-5deg-paged-844c155/inputs.json).

Первая физическая проверка C3 не дошла до D32. Два запуска
завершились кодом 1 при сочетании native Direct phase со
старым CPU batched preparer. Скрипт теперь возвращает ненулевой
код, если любая дочерняя проверка завершилась без отчёта.
`264cc17` использует native GPU preprocessing с явно прямыми draws
и проверяет фактические input/output instance slots и material
receipts. Скомпилирован обновлённый пример; ждёт следующего
GPU-слота вместе с исправленной парой 5°.
[Лог сборки примера](../../../artifacts/lighting/integration-base/release-bdb96ae2187edd6588d43722f668106a2131d4b7/shadow-build.log).

Повтор на том же viewer подтвердил фактическую высоту солнца
5,00000049° в обоих arms над морем (глаз 2 м). Источник совпал
побитово, как и все восемь GGX mip. При сравнении с прямым
численным интегралом по освещённым texels p95 относительной
ошибки luminance уменьшился с 4,49% для cosine до 1,40% для SH2.
Нужны проверки при движении солнца, над сушей, и проверка свежести
следующего кандидата reuse LUT. Стоимость была измерена в отдельной
серии без readback.
[Зарегистрированная пара 5°](../../../artifacts/lighting/integration-base/release-27f97facdd6d5418633d01f1dedad7ea053b4b51/atmosphere-registered-5deg-checked.json).

Второй запуск C3 с native Direct устранил ошибки подготовки
батчей и через 45 с завершился без приёмочного staging report.
Причину отказа готовности следует зафиксировать по каждой границе
cast/work-item, encode, completion и readback. Продолжается
независимая разработка atlas с private slots и CPU replay cooked
payload, без переключения runtime sampling.
[Второй нативный лог C3](../../../artifacts/lighting/integration-base/release-bdb96ae2187edd6588d43722f668106a2131d4b7/shadow-stage-261123-034507-794/positive.log).

Тестовая сборка `bdb96ae` выполнила 293 успешных теста, один
неуспешный и два ignored. Прошли сохранение lighting profile в
loose/pack, TLAS после редактирования и undo, точный стык samples
террейна после brush. Упавший тест маски брал последнюю запись
material table, которая является portal slab, вместо индекса
`instance_custom_data` masked TLAS instance. `57e7a4a` проверяет
реальные ordinal/UV/normal ranges и production resolution маски.
`6e6b81c` и `3086ee2` добавляют независимый HDR optical witness
со светлой и чёрной внеэкранной стеной, теневым receiver и
G-buffer/light probe readback. CPU геометрия и негативный тест
редьюсера прошли. Release и полный повтор viewer tests начаты на
`57e7a4a`. Требуется native серия для нового GI witness.
[Тестовый лог](../../../artifacts/lighting/integration-base/release-bdb96ae2187edd6588d43722f668106a2131d4b7/viewer-tests.log) ·
[Шаги GI и строгая проверка](gi/WALL.md).

Release `57e7a4a` и полный повтор прошли. 294 теста прошли,
два ignored. CPU preflight также собрал авторский мир со стеной
в placement-page pack (четыре записи). GPU результаты optical
fixture проверяются отдельно.
[Пин](../../../artifacts/lighting/integration-base/release-57e7a4a5437da6f2721cecfee5ab376ee0b34b99/binary.json) ·
[Полный повтор](../../../artifacts/lighting/integration-base/release-57e7a4a5437da6f2721cecfee5ab376ee0b34b99/viewer-tests.log).

`85fb7a4` учёл фактическую ротацию двух shadow instance buffers
и добавил одно сообщение на причину ожидания. Проверка нашла
рисуемый stock диапазон и точный mesh, но отклонила caster 0
из-за ожидаемого DrawFunctionId(1) при реально поставленном
DrawFunctionId(0). Следующая правка должна сверять функцию с
фактическим stock specialization и контрактом opacity/alpha.
[Диагностика](../../../artifacts/lighting/integration-base/release-85fb7a45332235f786aecdf07ac70216f3ba0aa8/shadow-positive.log).

`4ec5a4b` сверяет обе штатные функции opaque draw по фактически
поставленному stock материалу, а для mask сохраняет обязательный
материальный путь. Positive и revoke завершились кодом 0 на RTX
4070 Vulkan. Все 16 384 слова каждого private D32 совпали с
независимым stock crop. Opaque-only control отличается на 648
слов. В интерьере card 338 покрытых пикселей и 338 отверстий.
Физически выполнены два и один draw. Время двух draw 3,072 мкс
на этой фиксированной геометрии. Revoke отклонил публикацию;
positive подтвердил текущую generation. Это проверка отдельного
тайла, полноценные terrain и C2/C3 обновления ещё не измерены.
[Positive](../../../artifacts/lighting/integration-base/release-4ec5a4b01a6712113d347cd4e437732c885d622a/shadow-positive.json) ·
[Revoke](../../../artifacts/lighting/integration-base/release-4ec5a4b01a6712113d347cd4e437732c885d622a/shadow-revoked.json) ·
[Бинарник](../../../artifacts/lighting/integration-base/release-4ec5a4b01a6712113d347cd4e437732c885d622a/shadow-binary.json).

Стена GI дала восемь завершённых captures на `57e7a4a`, но
строгий редьюсер не квалифицировал ни одной deferred HDR-фазы.
Raw proof на готовом пикселе показывает `pass_id=0` и нулевой
G-buffer. Непрозрачные процедурные примитивы обслуживает штатная
forward ветка. Для заявленной
проверки нужен меш, который проходит реальную deferred подготовку.
Физическая геометрия, light/black donor, normal/muted и
восемь фаз сохраняются. Полезный перенос пока не принят.
[Восемь захватов и причина](../../../artifacts/lighting/gi/wall-57e7a4a-261123-035208-817/comparison.json).

## Кандидаты в следующих интеграциях

- `6ef4c0e` даёт отдельные ключи transmittance/multiscattering/sky/aerial
  и подтверждённые по submission повторные использования.
  Зависимости sky включают позицию и солнце; aerial также зависит от
  фактической jittered projection. 11 standalone проверок и Rust
  metadata пройдены. Нативные timings и image пары в движении нужны.
- `ae62b6d` — один локальный cubemap с атомарной публикацией шести
  граней и GGX для полностью резидентного помещения с примитивами.
  `d6c1adb` — отдельно опциональная SSR history с reprojection
  именно отражённой поверхности, проверкой depth и reset. Нужны
  native image/age/cost и measured admission. В одном зарегистрированном
  planar кадре зеркальный shadow parent занял 6,525 мс, экспорт
  0,017 мс. Измерение по всем кадрам требует явного view stamp.
- `ea0a9a2` сохраняет выбор каскада в fog через монотонный проход
  по splits. `ae7caca` использует интеграл среды до плоскости воды из
  того же half-march. `2d9a134` добавляет VFS record и одну
  приоритетную shadowed SpotLight в объём. Проверки WESL и 22 теста
  world прошли у исполнителя, требуются интеграция и native качество
  с привязкой к слоям. В этой версии water prefix требует
  соплоскостной воды, а spotlight fixture — активного солнца.
- `6a2a664` — отдельный теневой D32 atlas, каталоги и CPU packed
  payload. Для 130 тайлов на возврате подготовлены 1 424 страницы,
  18 общих LOD0 мешей и восемь shared alpha mip chains (11 184 800 B),
  при p95 26 066 входных instances на тайл. Эта стоимость до
  консервативной компакции. Нативного потребителя атласа пока нет.

Следующая общая сборка должна связать прототипы с фактическими
ресурсами. В первую очередь проверяем deferred receiver GI и
помеченные реальные RT jobs, raw visibility VBAO на тонких краях,
последовательные timed LUT arms, затем fog на глубине воды и
отдельном источнике, SSR history/scene probe и подготовку packed
теневого тайла. Нужны единый ledger и движение с поворотами,
порталами и стримингом. Принятие отдельных проверок не завершает
Balanced, Hybrid или RT Quality.

## Нативная проверка переноса GI и интеграция общего выпуска

`70a0101` заменил два процедурных получателя оптически эквивалентным
mesh, который проходит штатный deferred batching. Топология меша и
попадание лучей сверены по поставленным байтам. На неизменном viewer
`57e7a4a` новый placement-page pack прошёл восемь native captures.
Во всех восьми зарегистрированных фазах увидели pass ID 1 и
актуальный GPU atlas. Предсказание incident 147,38, фактическое
146,875–148,375. Вклад светлой стены 0,0222–0,0229 в линейных
каналах HDR. Чёрная стена дала точный ноль, внешние контроли совпали
побитово. `a72355c` также требует физические deferred receipts для
всех восьми фаз до сохранения. Полезный GI подтверждён на этой
геометрии и позе. Движение, старение поля и редакторское изменение
всё ещё проверяются отдельно.
[Нативные кадры, хеши и редьюсер](../../../artifacts/lighting/gi/wall-mesh-57e7a4a-261123-035754-353/comparison.json).

В рабочей ветке `29a73bb` — per-view exact LUT reuse, `309e366` —
локальная cubemap-проба, `12c61ca` — SSR history. В `2b01452`,
`e2b95ea` и `414c752` вошли упорядоченный выбор каскадов,
общая интеграция тумана до поверхности воды и затенённый SpotLight
из записи VFS. `d82de18` добавил raw AO readback для диагностики
без изменения runtime shader path профиля. При объединении
сохранены отдельные режимы ожидания fog, GI и AO.

`fe3e918` маркирует actual camera schedule на той же очереди и
submit в `gpu_view_rows.csv`. Job ID для RTGI и atmospheric
dispatch counts сохранены в прежних данных. Это позволяет
проверить цену полного зеркального вида и отдельно его parent
shadow interval, не складывая также стоимость вложенных каскадов.
`ad2197e`, `5f2f1d0` и `8939753` добавляют private directional
atlas/payload, слияние диапазонов по точному mesh/mask ключу и
отдельный native compact-прогон реальных cooked poses. Контроль
5° требует сохранения перекрывающих лучей вне camera frustum.

Первая общая сборка `a72355c` остановилась на borrow временного
диагностического handle в scene cubemap face copy. `6fd9d8b`
сохраняет handle до закрытия измеряемого интервала. Сборка и тесты
комбинации `8939753` запущены. Подготовлены замеры пяти совместимых
вариантов отражения, сравнение LUT на hold и snap-turn и отдельные
проверки AO, тумана, RTGI и теневой компакции.
[Сборка](../../../artifacts/lighting/integration-base/build-combined.ps1) ·
[Очередь проверок качества](../../../artifacts/lighting/integration-base/run-combined-quality.ps1) ·
[Ракурсы отражений](../../../artifacts/lighting/integration-base/native-8939753-reflections/inputs.json) ·
[LUT A/B](../../../artifacts/lighting/atmosphere/lut-reuse-29a73bb/README.md).

Выпуск `8939753` собрался за 6:14. В первой тестовой сборке
новый инициализатор `Tag` в unit test не задавал поля RTGI и LUT.
`2461dfe` заполнил только эти тестовые поля. Повтор дал 300
успешных viewer-тестов, 22 world-теста и два ignored. Состав
runtime-бинарника между ними одинаков.
[Выпуск](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/binary.json) ·
[Тесты](../../../artifacts/lighting/integration-base/release-2461dfe5b07e52e117a035769486889001eb177d/tests.log).

- В объединённом выпуске прошли восемь deferred HDR-фаз GI с
  фактическим предсказанным вкладом светлой стены 0,022217–0,022888
  и нулём для чёрной. Контроль снаружи совпал.
  [Повтор](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/quality-gi-261123-041131-532/wall/comparison.json).
- Vulkan компакция Coastal прошла на плотных и пустых колонках.
  Из 46 018 кандидатов остались 29 957, включая один допуск
  на погрешность. 13 групп, 4,352 мкс чистого GPU compute.
  При 5° из 60 535 остались 46 703, из них 37 023 вне камеры.
  15 групп, 6,112 мкс, ноль ложных отбрасываний. Стоимость
  raster и видимого применения ещё нужно измерить.
  [Исходное солнце](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/quality-shadow-261123-041113-383/current.json) ·
  [5°](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/quality-shadow-261123-041113-383/5deg.json).
- Два water-reflection запуска сохранили по 52 кадра. Native
  scene-probe наблюдал blue → red → blue → green при регистрации
  и отзыве. Отдельный SSR history witness не загрузил WESL:
  путь был продублирован, доноры не писали HDR/depth. `e9ad45b`
  назначает тот же shader handle и требует actual temporal
  draw в обоих примерах. Порог цвета не изменён.
  [Лог сцены](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/quality-reflection-261123-041115-929/scene-probe.log) ·
  [Исходный отказ SSR](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/quality-reflection-261123-041115-929/ssr-history.log).
- Raw VBAO прочитан 10 раз, строгий image gate завершился отказом.
  На открытом склоне high/full давал медиану 0,833 и ноль lit
  при пороге 0,95. Предобъявленный motion gate также отверг
  половинное разрешение на камне и левом положении alpha-slot.
  `e625b15` исправляет ошибочное занятие углового сектора и
  проекцию нормали. 32 сектора не зависят от radial quality;
  три численные проверки пройдены. Нужны новые native пары
  с исходными порогами.
  [Raw-отчёт](../../../artifacts/lighting/ao-contact/ao-witness/report.json).
- Пять roof captures заново подтвердили тень внутри тумана,
  разница при открытии крыши 10,1364 кода luma слева, ноль
  справа, совпали full и half ROI. Вода без отражений не получала
  `WaterBounds`, поэтому prefix оставался выключенным. `bb5004c`
  предоставляет геометрию воды обеим системам независимо.
  Первый spot capture при EV100 13 был равномерным; туман уже
  имел корректные GPU spans. Тот же отрицательный контроль при
  EV100 8 дал допустимый кадр на том же viewer. Остальные
  spotlight-сценарии ещё открыты.
  [Roof](../../../artifacts/lighting/volumetric-media-witness/combined-8939753-roof.json) ·
  [Water](../../../artifacts/lighting/volumetric-media-witness/combined-8939753-water.json) ·
  [EV8](../../../artifacts/lighting/volumetric-local-only-witness/runs/ev8-probe-261123-042238-512).

Пять стационарных arms на 3440×1440 с native DLAA подтвердили
реальные queue, camera и generation. На 203 валидных planar
строках весь зеркальный вид занял p95 6,859 мс, из них parent
shadow 6,533 мс и export 0,017 мс. У hybrid 6,885 и 6,562 мс.
Direct SSR export p95 0,019 мс; temporally reprojected export
с копией uniform 0,025 мс, 377 подтверждённых кадров. Работа
в shader воды дополнительно требует атрибуции. В planar 75
foreground строк не вошли из-за неполных timestamps; среди
причин поздний shadow timer с одинаковыми ненулевыми ticks
без работы на Direct views. `1122c39` начинает этот интервал
при наличии соответствующего вида и сохраняет реальные
indirect и late draw затраты. `13e0a80` добавляет ограничение
площади растеризации зеркальных теней с консервативным
приоритетом покрытия. Нужна проверка качества и A/B времени.
[Интервалы всех пяти arms](../../../artifacts/lighting/integration-base/native-8939753-reflections/view-cost.json).

Exact LUT снизил p95 объединения stage intervals в hold
0,306176 → 0,166912 мс, на snap маршруте 0,329728 → 0,172032 мс.
Первые видимые поколения всегда рассчитывали все четыре этапа.
На пяти поворотах reuse arm пересчитал aerial, остальные три
использовались без dispatch. В 114 строках hold и 1 597 строках snap
reuse требовал только aerial (jitter). Visual aerial equivalence
и итоговая цена вместе с volumetrics остаются отдельными gates.
[LUT timings и exact cut receipts](../../../artifacts/lighting/integration-base/release-8939753a3c3eaa6528803836d05d1926c9e55787/lut-ab-261123-041857-552/report.json).

`230a8e9` привязал RTGI atlas к физической texture/view generation,
перенёс начальную запись нулей на GPU и размечает её фактический
submit. Изолированный нативный контроль нулевого readback из
загрязнённой RGBA16F прошёл. Эту гарантию ещё предстоит проверить
в viewer при движении и смене данных. `7b90621` подготовил
нативный GI editor route для move, undo, redo и ручного reopen
готового пакета с работой обычного WorldEditor. `51f9e86`
добавил fog в общий профиль и причину fallback в редакторе.
`75b26a8` и `1a6f88f` доставили certified-empty и native
packed D32 comparison. Все эти изменения вошли в собираемый
`1122c39`. Его кадры и тесты будут проведены на его собственных
пинах.
[Native atlas control](../../../artifacts/lighting/gi/atlas-init-1599923/native-control.log) ·
[Нативный маршрут редактора](gi/capture_editor.ps1).


## Проверки общего выпуска f1414d5

Первая сборка остановилась на видимости `ActiveFog` в расписании
приложения. `f1414d5` экспортирует тип в пределах viewer.
Проверены 302 viewer-теста и 22 world-теста, 3 ignored.
[Пин выпуска](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/binary.json) ·
[Тесты](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/tests.log) ·
[Коды native запусков](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/native-suite-exits.json).

- Packed shadow на реальных позах Coastal совпал с неотсечённым
  контролем до каждого из 17 956 слов D32 для обычного солнца и 5°.
  Исключение masked крон изменило соответственно 10 230 и 8 772 слова.
  Compute занял 4,768 и 6,272 мкс. Нативный raster одного плотного тайла
  снизился 3,912 → 2,738 мс и 5,246 → 4,295 мс. Это измерение одной
  растеризации. Этого недостаточно для тёплого бюджета теней
  1,60 мс, если растеризовать такие тайлы каждый кадр. Нужны
  удержание готовых тайлов и ограниченные обновления.
  [Обычное солнце](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-shadow-261123-043108-896/depth.json) ·
  [Низкое солнце](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-shadow-261123-043108-896/depth-5deg.json).
- GI прошёл повторный deferred контроль восьми фаз. Отдельный
  forward editor route также прошёл восемь фаз на фактических
  командах move, undo и redo и повторном открытии сохранённого pack.
  HDR вклад в исходной и восстановленной позе 0,02258–0,02295.
  В сдвинутой, redo и повторно открытой позах вклад нулевой.
  Требуется ещё measured time to useful light при движении, cut и
  независимых пространствах.
  [Deferred](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-gi-261123-043209-855/wall/comparison.json) ·
  [Editor](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-gi-editor-261123-043112-490/editor/comparison.json).
- SSR history прошёл десять реальных контрольных состояний, включая
  движение, cut, смену пространства и отсутствие донора. Нативные
  вода и кубическая проба прошли. Primary eye физически закодировал
  SSR reprojection до чтения результата при water-history.
  Дополнительный зеркальный fixture падал на Vulkan при изменении
  `NoIndirectDrawing` у уже отрисованной камеры. Штатная камера
  создаётся сразу в direct режиме. `faeec89` приводит fixture к
  тому же созданию с сохранением его 30 контрольных кадров.
  [SSR](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-reflection-261123-043153-162/ssr-history.log) ·
  [Water history](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-reflection-261123-043153-162/water-history.log) ·
  [Сбой fixture](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-reflection-261123-043153-162/mirror-footprint.log).
- VBAO прошёл все 18 статических ROI, контроль травы и движение
  кадра в области alpha-hole. Остался отказ на движении возле
  камня. p95 residual half 0,1982/0,2007 против full
  0,0965/0,0947. Пороги исходного контроля сохранены. Нужны
  исходные half guides для разделения ошибок оценки и реконструкции.
  [Raw AO report](../../../artifacts/lighting/ao-contact/ao-corrected-witness/report.json).
- Туман до поверхности воды прошёл три нативных gate. В затенённой
  области слева снимаем тень и получаем 5,14 кода luma на opaque
  и 6,28 на blended, справа ноль. Prefix и post одинаковы выше
  воды. За непрозрачной поверхностью ошибка distance control
  0 против 6,83 кода у post. Spot с активным солнцем прошёл
  четыре проверки, включая +7,706 кода слева и ноль справа
  при снятии окклюдера. Наблюдения тёплых GPU кадров около 0,72 мс
  для half sun и 1,14 мс для half sun+spot уже выше доли 0,40 мс.
  Это одиночные samples эффекта без полной цены атмосферы.
  [Вода](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-fog-261123-043329-045/captures/comparison.json) ·
  [Spot](../../../artifacts/lighting/integration-base/release-f1414d576a2e6999040fd2c65208fa41b76cd239/quality-spot-261123-043344-232/captures/comparison.json).

Нативный Coastal `sea-still` A/B с той же сборкой подтвердил
названные интервалы на 262/275 кадрах в фокусе, без ошибок
сопоставления GPU. В 275 кадрах B сужены все четыре каскада.
Mirror p95 6,868 → 6,492 мс, вложенные тени 6,543 → 6,166 мс,
экспорт 0,0174 мс в обеих сериях. Отождествлять уменьшение
кадра с полным бюджетом отражений нельзя. Эффект сам остаётся
дороже 0,70 мс. Два startup target PNG отличаются максимум
на 3 кода канала. Это сравнение отдельных кадров DLAA,
которые не синхронизированы по истории фильтра.
Следующая оптимизация проверяет фактические mirror donor
phases перед теневым raster, сохраняя штатный coverage при
неизвестном вкладе. Для плотных отражённых видов ключевое
общее решение остаётся атлас rigid C2/C3 с живым overlay.
[Mirror A/B](../../../artifacts/lighting/integration-base/native-1122c39-mirror/view-cost.json).

В новую общую сборку `56e2a6e` перенесены `faeec89`,
`96da217` (независимый spot-only fog с фактической причиной
fallback) и bounded receiver table `56e2a6e`. Получатель
пока проверяется в изолированном GPU-примере с двумя
отдельными слоями и проверкой отзыва. C2/C3 runtime замена
ещё не развёрнута. Текущие следующие работы: гиды VBAO и
motion gate, shadow donor admission, shared atlas/overlay,
таймер полезного восстановления GI и общий GPU ledger.


## Выпуск 56e2a6e

Release DLAA собран за 5:34. Повторно прошли 302 viewer-теста
и 22 world-теста, 3 ignored. Native RTX 4070/Vulkan подтвердил:

- Все 30 image controls зеркальной камеры. В проверочной области
  после отсечения сохранились затенённый чёрный и освещённый
  красный 132,5. Второй вид сохранил синюю область 73,5.
  Продолжение работы — сократить стоимость при наличии
  сертификата фактических доноров этой камеры.
- GPU lookup: семь точек в двух физических слоях, включая края
  тайлов, пустую колонку и invalid projection. Все пары
  visibility/validity совпали. Отзыв исходного каталога запретил
  повторную публикацию таблицы. Это прямой тест GPU lookup,
  штатный C2/C3 receiver пока ждёт production producer.
- Туман только от SpotLight прошёл четыре проверки. При снятии
  затенения в объёме слева восстановилось 8,1364 кода luma,
  справа разница нулевая. Budget 0 и неподходящий источник
  дали тот же результат, что эффект off. Half и full
  совпали в контрольных ROI. Отдельные тёплые отсчёты
  около 0,59 мс (half) и 1,83 мс (full) выше бюджета всего
  пакета тумана и атмосферы 0,40 мс. План следующей проверки —
  quarter march с прежними условиями depth/edge reconstruction.

[Тесты](../../../artifacts/lighting/integration-base/release-56e2a6e4f4c0b9bacdf662831d508b0a106e8372/tests.log) ·
[GPU lookup](../../../artifacts/lighting/integration-base/release-56e2a6e4f4c0b9bacdf662831d508b0a106e8372/quality-shadow-261123-044740-781/lookup.json) ·
[Зеркало](../../../artifacts/lighting/integration-base/release-56e2a6e4f4c0b9bacdf662831d508b0a106e8372/quality-reflection-261123-044744-109/mirror-footprint.log) ·
[Spot-only](../../../artifacts/lighting/integration-base/release-56e2a6e4f4c0b9bacdf662831d508b0a106e8372/quality-local-261123-044800-953/captures/comparison.json).

Все 12 native прогонов AO/contact на `valley-still` завершились.
Четыре режима и A/A в двух порядках, 107–113 подтверждённых
GPU строк на прогон, 3440×1440 native DLAA. Dedicated SSAO
p95 0,255–0,256 мс, из них реконструкция около 0,117 мс.
Контрольный A/A разброс общего prepass/shading union p95
0,599 мс превышает обе доли. Редьюсер сохранил исходы
unresolved для применения AO и fused contact. p95 широких
графов оставлены как контекст. Повтор той же шумной
атрибуции не даст нужной границы. Готовится сравнение
на тех же GPU lighting inputs. Половинный VBAO также
сохраняет непройденный motion gate.
[Пин серии](../../../artifacts/lighting/ao-contact/budget-corrected-56e2a6e/inputs.json) ·
[Отчёт](../../../artifacts/lighting/ao-contact/budget-corrected-56e2a6e/report.json).


## Общий учёт и следующая сборка 5266f03

`c13883c` строит per-queue union в окнах реального времени
исполнения, учитывает вложенность и разносит пересекающие
окна работы. 2 983 окна трёх архивов прошли точный replay
с сохранением исходных ticks и явно неприсвоенных границ.
Срезы без фильтра фокуса дают нижнюю границу пакета p95
8,740 мс на 332 planar-hold кадрах, 19,433 мс на пяти
snap cuts с reuse LUT и 19,666 мс на 124 AO/contact
hold кадрах. Из них выше 6 мс соответственно 332, 2 и 124.
Непокрытые применения и расходы времени не считаются нулём.
`bbc5d65` связывает реально отрисованную грань сцены с eye
и поколением cubemap. Проверены пять Python тестов ledger
и повтор всех сырых отчётов. Полная память и native RTGI
update triplets ещё открыты.
[Сырые отчёты и кадры ledger](../../../artifacts/lighting/package-ledger-56e2a6e/integrated-replay).

- `516b6c5` сохраняет точного владельца cooked members и
  существующие typed RTGI mask receipts. `b98ea7b`
  связывает два массива с tap композиционной выборки.
  При интеграции перенесли static sun bindings на 42–44
  и layout bit 20. Opaque snapshot, planar и fog сохраняют
  прежние привязки. Новое доказательство должно проверить
  противоположные blockers и stock fallback.
- `cf35e72` и `88420b6` загружают одну immutable геометрию
  и mip chains из реального Stream snapshot через очереди.
  Admission использует CPU deadline, bound одной операции
  и in-flight bytes до fence. Общей кадровой квоты байт нет.
  Смена солнца отзывает покрытие, загрузка мешей не повторяется.
  Существующий leaf умеет только первое покрытие и safe
  fallback при новых углах. Оно не включает замену C2/C3.
  [Пин диагностики startup и поворотов](../../../artifacts/lighting/integration-base/native-5266f03-arena/inputs.json).
- `e9a1ca2` записывает точные half depth/normal/visibility
  guides в пару того же render frame. Прошлый анализ нашёл
  десятки худших пикселей дальше 5 см от расчётного силуэта.
  Replay отличит ошибку реконструкции от ошибки самой оценки.
  [AO guide witness](../../../artifacts/lighting/ao-contact/ao-guide-witness/README.md).
- `56e5498` добавил cut между двумя комнатами, полезный свет
  и измерение задержки от смены до прочтения HDR. `5266f03`
  добавил opt-in cooperative ray groups. Исходный lane kernel
  остаётся по умолчанию. Проверка на одной сборке сравнит
  ordered lobe contribution и время от смены до первого
  и устойчивого результата при исходных 250/1000 мс.
  [Запуск A/B](gi/capture_workgroups.ps1).
- `903832e` добавил Quarter fog и те же правила depth resolve
  и prefix. На 3440×1440 march использует 860×360. Вырос охват
  проверки на thin rod и границе воды. 25 вариантов WESL и
  odd-size вычисления прошли офлайн. Это кандидат для
  дальнейшего бюджета, без продвижения в default.
  [16-arm native witness](../../../artifacts/lighting/volumetric-quarter-witness/README.md).

`5266f03` собирается с теми же release/DLAA флагами.
Коммит отражения `807b802` оставлен у исполнителя до
подтверждения draw function, pipeline и bounds реальной
геометрии. Работа над динамическим overlay для C2/C3
продолжается независимо. Пока полные тени, Hybrid, RT Quality
и итоговые бюджеты пакета остаются открыты.


## Нативные результаты 5266f03

Выпуск DLAA собрался, первый CPU запуск нашёл старое ожидание
отказа для `resolution=quarter`. `22ce2b6` сохраняет негативный
контроль для неизвестного режима и проверяет Quarter вместе с
water prefix. Runtime выпуска тот же. Повтор прошёл 311 viewer-
и 22 world-теста, 3 ignored.
[Пин выпуска](../../../artifacts/lighting/integration-base/release-5266f03ee726f878381260ee7479265861113f8c/binary.json) ·
[Тесты](../../../artifacts/lighting/integration-base/release-5266f03ee726f878381260ee7479265861113f8c/tests-quarter-config.log).

- Quarter fog прошёл все 16 capture arms и девять quality checks.
  Ниже однокадровые тёплые затраты fog на одинаковых настройках
  и нативном разрешении выхода: roof 0,707 → 0,275 мс, opaque
  water 0,771 → 0,286 мс, blended 0,769 → 0,288 мс, spot-only
  0,589 → 0,243 мс. Roof/local ROI восстановление и пары
  opaque/blended сохранились. На трёх контрольных высотах тонкий
  стержень изменял те же два столбца и ноль за допуском.
  Пакет 0,40 мс с LUT/атмосферой требует отдельной маршрутной
  серии. В работе стабильная проекция aerial LUT.
  [Нативные сравнения](../../../artifacts/lighting/integration-base/release-5266f03ee726f878381260ee7479265861113f8c/quality-fog-quarter-261123-050720-071/comparison.json).
- Два D32 массива действительно прочитаны в обновлённом
  private lookup. Разные rigid и overlay blockers подтвердили
  композицию видимости, bad projection и отозванные данные
  остались invalid. Packed raster с полной и компактной
  геометрией снова совпал для обычного солнца и 5°.
  [Native lookup](../../../artifacts/lighting/integration-base/release-5266f03ee726f878381260ee7479265861113f8c/quality-shadow-261123-050720-772/lookup.json).
- Реальный uploader из Stream подготовил 1 480 страниц,
  484 108 размещений, 18 геометрий и восемь alpha-текстур.
  В native snap запрошен один GPU arena на 51 134 312 Б.
  246 активных upload steps заняли p95 176, p99 180,
  max 193 мкс CPU при настройке 250 мкс. In-flight максимум
  524 288 Б, создание 393 мкс. Одна операция заняла 89 мкс
  при калибровке 75 мкс. От подготовки до GPU-ready прошло
  17,82 с. Повторных аллокаций на поворотах камеры нет.
  Нужна более быстрая доставка, сохраняя budget и предел
  памяти. Эти числа не измеряют цену живой замены C2/C3.
  [Нативный лог](../../../artifacts/lighting/integration-base/native-5266f03-arena/arena-snap-261123-051003-952/viewer.stderr.log).
- VBAO sidecars на исходном тесте дали разницу GPU/replay
  не больше 0,000489. У камня median эффективных taps ≈3
  из четырёх, ноль белых fallback. Offline flat-four с
  теми же depth/normal bounds уменьшил rock motion p95
  с 0,19834/0,20088 до 0,14845/0,15504 и прошёл
  неизменённые граничные тесты. Native вариант всё ещё
  требует проверок на двух разрешениях.
  [Reconstruction replay](../../../artifacts/lighting/ao-contact/ao-guide-witness/guide-replay.json).
- На wall witness все зарегистрированные HDR пиксели,
  lobe и material receipts совпали между Lane и RayGroup.
  Восемь фактических jobs на arm: медиана чистой трассировки
  2,180096 → 0,096256 мс, 11 → 4 batches, от trace start
  до результата 384,05 → 150,91 мс. Это изолированная
  геометрия, не доказательство полной задержки при cut.
  [Wall-only report](../../../artifacts/lighting/integration-base/release-5266f03ee726f878381260ee7479265861113f8c/quality-gi-workgroups-261123-050720-071/wall-only-report.json).
  В скрипте одиночный `--cut` раскладывался на символы
  PowerShell. `22ce2b6` сохраняет аргумент массивом и выводит
  первичную preflight ошибку при отсутствии отчёта. После
  исправления обе cut серии сняты, обе отклонены по
  `incompatible active atlas on target view`. В логах
  отказ на конце старого окна уже после отзыва Published
  приложением. Точных физических идентичностей для этих
  кадров в старом наблюдателе нет. Прорабатывается единый
  снимок фактически извлечённого хозяина с сохранением
  проверки всех кадров. Отдельный raw HDR replay показывает
  первый полезный результат group 349–351 мс при правках
  и 427–447 мс при cut/reopen. Порог 250 мс остаётся
  непройденным даже при исправлении атрибуции.
  [Cut в варианте группы](../../../artifacts/lighting/integration-base/release-5266f03ee726f878381260ee7479265861113f8c/quality-gi-workgroups-261123-050720-071/group/cut/comparison.json).

В `bfd93e8` собраны следующие совместимые листья для
очередного выпуска: `3faf669` / `c6be252` mirror admission
по проверенным opaque donor draws и их bounds, `b92d1ec`
точный ранний отказ до bilinear contact taps, `67785ab`
deferred contact timing при фиксированных GPU входах,
`5ced6d8` flat-four VBAO, `abf470a` наблюдатель реальных
allocator suballocations, `21d8f4d` / `bfd93e8` растеризация
приватных shadow layers с time admission и накоплением
порций до одного валидного результата. Эти изменения
требуют отдельной нативной приёмки. Динамический overlay
и его сравнительная отрисовка ещё в изолированном worktree.

Сборка `bfd93e8c47b77ecf403dc786ed4bc1931d816a88` запущена.
Следующие GPU-проверки используют exact build receipt и
свободный слот: donor-bound quality и Coastal A/B, flat-four
960×720 и 3440×1440, frozen deferred contact, backing memory
и диагностика обновления private atlas. Исходные native
срезы сохраняются.


## Нативная серия bfd93e8

Release DLAA `bfd93e8c47b77ecf403dc786ed4bc1931d816a88`
собран за 8:08. Прошли 321 viewer- и 22 world-теста,
3 ignored. Сценарии запускаются последовательно в quiet
RTX 4070 Vulkan slot. Два отказа сохранены с исходными
порогами и логами.
[Пин](../../../artifacts/lighting/integration-base/release-bfd93e8c47b77ecf403dc786ed4bc1931d816a88/binary.json) ·
[CPU](../../../artifacts/lighting/integration-base/release-bfd93e8c47b77ecf403dc786ed4bc1931d816a88/tests.log) ·
[Коды native](../../../artifacts/lighting/integration-base/release-bfd93e8c47b77ecf403dc786ed4bc1931d816a88/native-suite-exits.json).

- Оптические пары stock/scissor зеркальных теней снова
  совпали. В donor fixture стадия 30 дала ожидаемые тёмный
  пиксель [0,0,0] и неизменный второй вид [0,0,73,5],
  но `no_donor_maps` не подтвердил сокращение карт.
  Stock `Opaque3d` использует MainEntity и PLACEHOLDER
  для прямых unbatchable мешей без обязательного main-world
  RenderEntity. `f61dac2` учитывает физическую форму этой
  постановки в очередь, сохраняя совпадение mesh/material,
  pipeline, instance, light view и producer generation.
  Девять целевых CPU тестов прошли у исполнителя. Coastal
  A/B не стартовал до исправления gate. Новые receipts
  разделяют точные причины отказа.
  [Исходный отказ](../../../artifacts/lighting/integration-base/release-bfd93e8c47b77ecf403dc786ed4bc1931d816a88/native-donor-fixture.log) ·
  [Пин будущего A/B](../../../artifacts/lighting/reflections/donor-bounds-ab/README.md).
- Flat-four прошёл нативные static/motion/grass gates
  на 960×720. Rock motion p95 0,14856/0,15508.
  На 3440×1440 захват и точный sidecar replay прошли
  (max abs 0,000489), motion rock 0,17413/0,17620
  и alpha hole 0,14111/0,14645 не прошли. Static
  open-slope reference тоже отклонён. У 184/184
  sampled receivers в каждой широкой позе подтверждены
  плоскость, relative reverse-Z error ≤0,000637 и
  normal error ≤0,068°. High/full осветил ≥0,95
  только 1/184 на той же плоскости. Причина по
  геометрии shader rays: P00 применялся к обеим
  осям. При aspect 3440:1440 Y-компонента
  сжималась до ≈0,419 и выходила из нужного среза.
  `3aeaf56` применяет отдельные P00/P11, сохраняя
  четыре taps, физические маски и прежние пороги.
  Четыре локальных теста геометрии прошли.
  [960](../../../artifacts/lighting/ao-contact/ao-flat-four-960/report.json) ·
  [3440](../../../artifacts/lighting/ao-contact/ao-flat-four-3440/report.json) ·
  [Reconstruction replay](../../../artifacts/lighting/ao-contact/ao-flat-four-3440/guide-replay.json).
- Frozen deferred contact дал 54 ABBA и 55 BAAB
  физических пары. Доплата за steps p95 0,02253
  и 0,03174 мс, p99 0,02304 и 0,03174. Повторы
  того же состояния p95 до 0,01126 мс. Цена
  forward, transparent, отдельного off-permutation
  и весь порог 0,15 мс остаются открыты.
  [Тайминги](../../../artifacts/lighting/ao-contact/contact-trace-frozen/bfd93e8-261123-052620-061/contact-trace-report.json).
- Allocator observer подтвердил 571/2 074
  снапшота после реальных submit, ноль dropped.
  В измеренных группах пиковый physical backing
  25 486 624 Б на planar hold, 41 363 472 Б на
  SSR+fog snap. Два повторных ракурса на snap
  подтвердили точные plateau и состав классов.
  Whole allocator peaks 670 193 296 / 632 831 040 Б
  относятся ко всем ресурсам процесса. Тени, AO,
  AS scratch и CPU owner пока не полностью
  размечены, это нижняя граница.
  [Planar](../../../artifacts/lighting/allocator-5266f03/allocator-261123-052949-011/sea-planar/memory/memory_report.json) ·
  [SSR/fog](../../../artifacts/lighting/allocator-5266f03/allocator-261123-052949-011/snap-ssr-fog/memory/memory_report.json).
- Private atlas Coastal из реального cooked Stream
  создал одну физическую аллокацию 5 674 096 Б.
  Из 79 nonempty в новой конфигурации опубликованы 78,
  263 физических порции, p95 588,704 мкс, максимум
  697,376. Один отказ на (1,7) с равными raster ticks,
  valid total 19,84 мкс из 129,054. `e703930`
  допускает такое равенство при порядке границ,
  положительном общем интервале/compute и подтверждённом
  completion. Упорядоченные Clear/Load/Store,
  generation и GPU budget не меняются.
  От подготовки arena до ready ≈3,68 с
  против 17,82 с в исходном диагностическом запуске.
  Изменены build и capacity. 106 upload steps,
  CPU p95 167 мкс и max 246 при 250, одна операция
  107 против bound 100 мкс. Warm-up от создания атласа
  до 78 layers ≈12,69 с. Это отдельная цена создания
  приватных слоёв, полные штатные тени рисуются.
  [Точные логи и config](../../../artifacts/lighting/integration-base/native-bfd93e8-atlas/atlas-snap-261123-053114-533).

Следующие листья в рабочей ветке: `4c655a0` native D32
контроль накопленных порций, `474cbad` stable
aerial-ray LUT c сохранением unjittered projection и
production UV remap, `22633be` exact extracted GI
ownership, `14fc7a0` ускорение малых trace jobs по
проверенному на том же GPU upper estimate. Для GI
прежние 349–447 мс остаются отрицательными latency
baseline. Новые подтверждения отдельно покажут реальный
first draw, encode и map. Изолированный C2/C3 stock
replay и per-eye stamp интегрированы до `b488c83`.
Shadow RT visibility развивается отдельным пайплайном
на общем сертифицированном AS. Полные бюджеты и
режимы Balanced, Hybrid, RT Quality ещё не приняты.

[Private overlay verification](../../../artifacts/lighting/stock-overlay-9f260df/README.md) ·
[Stable aerial verification](../../../artifacts/lighting/atmosphere/stable-aerial-5266/README.md).


## Интеграция проверки 70ae2d0

В `36fae22` включено именование фактических ресурсов
stock shadows, arena/atlas/staging, full/half SSAO.
Новые метки читаются только в memory capture. 26
проверенных creation classes и два класса optical
pilot. Старые отчёты воспроизведены без ретроспективной
переатрибуции. Новые pinned arms охватывают snap с обоими
AO режимами и отдельно положительные GPU jobs RTGI.
[Memory runner](../../../artifacts/lighting/allocator-shadow-ao-02daa1c/run.ps1).

`70ae2d0` добавляет опциональный реальный потребитель C2/C3
в основном виде Hardware2x2. Таблица сначала отключена.
Два актуальных replay receipts со stock transforms,
atlas generation, scene, frame и физическими layers
позволяют включить выборку в encoder перед lighting.
Край footprint учитывает переход C1→C2, bias и tap apron.
Полные штатные карты сохраняются для всех fallback,
portal, fog и unsupported материалов. Budget-off и
revocation остаются наблюдаемыми контрольными режимами.
Masked crowns продолжают нуждаться в доказательстве
эквивалентности LOD и mip перед удалением stock draws.

Новый пакет source `70ae2d035075825b48b8e773b16ee5bdac910ea2`
строится с pin для обоих физических D32 overlay уровней.
После CPU проверок native smoke проверит C2/C3 и staged
D32, owner-fixed adaptive GI cut, donor fixture и Coastal
A/B, AO на 960×720/3440×1440 после P00/P11 исправления.
Отдельны серии real receiver, stable aerial и память.
[Скрипт native smoke](../../../artifacts/lighting/integration-base/run-70ae2d0-quality.ps1).

### Нативные результаты 70ae2d0

Сборка DLAA заняла 7:49. Прошли 325 viewer- и 22 world-теста,
3 ignored. Сценарии использовали RTX 4070 и Vulkan.
[Пин](../../../artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/binary.json) ·
[Коды сценариев](../../../artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/native-suite-exits.json).

- Оба native D32 сравнения накопленных порций прошли.
  Clear→Load на том же физическом слое воспроизвёл
  single-dispatch depth побитово для исходного угла и
  солнца 5°. Без masked foliage отличаются 10 230 и
  8 772 слова. Эта серия проверяет depth, отдельная
  серия staged runtime измеряет цену порций.
  [Исходный угол](../../../artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/quality-shadow-261123-054740-782/depth.json) ·
  [5°](../../../artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/quality-shadow-261123-054740-782/depth-5deg.json).
- Исправленный planar donor fixture прошёл 34 контроля.
  Известный shadowed/lit donor убирает три карты, пустой
  убирает четыре, неподтверждённый сохраняет fallback.
  В Coastal 282 control и 281 candidate подтверждённых
  кадра выбрали одинаковые каскады и scopes. Mirror
  p95 6,117 / 6,086 мс, его тени 5,790 / 5,759 мс.
  Практический выигрыш и предел 0,70 мс не подтверждены.
  [Fixture](../../../artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/native-donor-fixture.log) ·
  [Coastal A/B](../../../artifacts/lighting/reflections/donor-bounds-ab/261123-054749-909-70ae2d0/view-cost.json).
- VBAO на 960×720 прошёл все исходные проверки. При
  3440×1440 все static masks и grass control прошли.
  На склоне в центре 218 348 из 218 421 reference pixels
  освещены, alpha-hole motion p95 0,07364/0,07179 проходит.
  Rock motion half 0,18614/0,18452 остаётся выше порога,
  full даёт 0,10164/0,09889. Применяемую по умолчанию
  политику качества и полный бюджет AO пока не меняем.
  [960](../../../artifacts/lighting/ao-contact/ao-projection-960/report.json) ·
  [3440](../../../artifacts/lighting/ao-contact/ao-projection-3440/report.json).
- Во всех четырёх GI arms проверены реальные владельцы
  atlas и linear-HDR transfer. Правка, undo и redo
  восстанавливают подтверждённый результат за 165,8–183,7 мс.
  Вход в holding/reopen wall остаётся на 279,5–280,0 /
  272,2–277,6 мс при пороге 250. Первый физический draw
  после cut наблюдался за 254,8–263,4 мс. Все 20 измеренных
  post-mutation jobs трассировали 256 probes одной выдачей
  по измеренной калибровке. Основное ожидание cut находится
  до выдачи GPU и при публикации. A/B в этом тесте
  меняет вклад в изображение, обе руки используют scheduler.
  [Точный GI cut отчёт](../../../artifacts/lighting/integration-base/release-70ae2d035075825b48b8e773b16ee5bdac910ea2/quality-gi-cut-261123-054738-978/comparison.json).
- В C2/C3 proof оба примера остановились при первом
  Wilderness update без `GrassWindFrame`. `0986564` добавляет
  штатные плагины grass и far-grass только в fixture, без
  изменения проверяемых caster/depth invariants.
  Пересборка примера 9,85 с. Vulkan C2 и C3 прошли.
  Stock и полный replay совпали по всему D32. Исключение
  одного opaque draw изменило 578/220 слов внутри
  подтверждённого участка, ноль снаружи. Checker alpha
  holes, terrain, неполное членство и ordinary mesh
  сохранились. Stale generation и alias stock texture
  отдельно отвергнуты.
  [C2](../../../artifacts/lighting/integration-base/overlay-fixture-09865646962c921ef041f9305ac67435efbc1c40/c2.json) ·
  [C3](../../../artifacts/lighting/integration-base/overlay-fixture-09865646962c921ef041f9305ac67435efbc1c40/c3.json) ·
  [Пин fixture](../../../artifacts/lighting/integration-base/overlay-fixture-09865646962c921ef041f9305ac67435efbc1c40/binary.json).

### Полный учёт и первый live C2/C3

Пересчёт подтверждённых GPU timestamps полного `bfd93e8`
snap-turn дал нижнюю границу p95 18,661 мс и p99 31,882 мс
по 2 061 окнам. В 1 829 удержаниях p95 18,432 мс. 589 окон
превысили 6 мс. Сюда входит штатный CSM. Forward
lighting, часть fused contact/GI, общая подготовка CPU и
ненаблюдаемые очереди остаются вне учёта, полный бюджет
4,50/6,00 мс не выполнен.
[Ledger](../../../artifacts/lighting/integration-base/native-bfd93e8-atlas/atlas-snap-261123-053114-533/ledger/report.json).

В положительном Coastal optical arm на `70ae2d0` приватный
атлас опубликовал 79 непустых тайлов без unavailable.
Его таблица содержит 130 слотов. Все 423 попытки
подготовки дали ноль доказанных opaque exclusions для
обоих каскадов, CPU median 1,306 мс. 417 C2 replay
закончились с 4 681 командами каждый, CPU median 2,583 мс.
Подтверждения C3 и selection armed отсутствуют. В 422
кадрах записан `CpuBudgetExhausted`. Включённый штатный
fallback сработал. Серию остановили перед A/A/R после
отсутствия положительной регистрации. Следующий патч
должен найти причину пустого покрытия и прекратить
повторные неподходящие replay до draw, сохраняя budget
и физический контроль входов.
[Coastal B](../../../artifacts/lighting/shadows/optical-c2c3/B-261123-055348-286/viewer.stderr.log).

`0ae2852` переносит private overlay allocation после
физической проверки обеих фаз. При нуле исключений хотя
бы в одном каскаде не выделяет scratch и не отправляет
replay. Это страховка в экспериментальном режиме. В
native B входные claims при этом существовали. Проверяем
порядок подготовки model/preprocessor bindings и реальное
пересечение с phase bins.

### Память теней и AO

Два новых Coastal snap-turn arm на `70ae2d0` завершились.
По 2 053 действительных allocator snapshots, без dropped.
Пиковый объём размеченного освещения составил 185,91 МиБ
с half AO и 206,11 МиБ с full. Плато по байтам и классам
точно совпали для обоих повторяющихся ракурсов в обеих
сериях. Пик всего backing в allocator процесса 690,13 /
710,34 МиБ. Это наблюдение за владением, вне него остаются
часть unlabelled/shared ресурсов, доставка/driver и CPU.
RTGI arm остановился до рендера на неизвестном поле
`static_group_hiz_budget_us` из более ранней ветки.
Восстанавливаем отдельный конфиг этого arm под схему 70.
[Half](../../../artifacts/lighting/allocator-shadow-ao-02daa1c/source70-261123-055715-282/allocator-261123-055715-745/atlas-ao-half/memory/memory_report.json) ·
[Full](../../../artifacts/lighting/allocator-shadow-ao-02daa1c/source70-261123-055715-282/allocator-261123-055715-745/atlas-ao-full/memory/memory_report.json) ·
[Лог запуска](../../../artifacts/lighting/allocator-shadow-ao-02daa1c/source70-261123-055715-282/run.log).

`39233e6` добавляет отдельный frozen contact probe для
deferred, forward opaque/masked и transparent, включая
контроль water/terrain permutations. Замер сравнивает
те же draw commands и входы при configured steps, zero
steps и реально выключенной permutation. Полная стоимость
считается только при доказанном compiled-off результате всех
трёх фаз в одном submission. Новый release и native
0,15 мс gate ещё впереди.
[Сценарий проверки](../../../artifacts/lighting/ao-contact/contact-trace-frozen/FORWARD.md).

Исправленный отдельный RTGI sweep `70ae2d0` прошёл до
запрошенной контрольной точки первого turn. Из архивного
конфига убраны четыре неподдерживаемых Hi-Z поля, 27
остальных полей и значения RTGI подтверждены по точному
бинарнику и пинам. Получены 2 598 snapshots без dropped
и 2 356 измеренных moving rows. 23 поколения имеют
совпавшие GPU receipts BLAS/TLAS/atlas init/trace и свой
физический atlas. Максимум по помеченным классам:
108,16 МиБ суммарно, BLAS 306 464 Б, TLAS 25 856 Б,
irradiance atlas 34 288 Б. Это диагностическая серия
allocator на пути до первого turn. Она не заменяет
ordinary timing полного маршрута или проверку памяти
всех ресурсов пакета.
[Пин и запуск](../../../artifacts/lighting/allocator-rtgi-sweep-70ae2d0/preflight-receipt.json) ·
[Memory](../../../artifacts/lighting/allocator-rtgi-sweep-70ae2d0/rtgi-sweep-261123-060233-554/rtgi-sweep/memory/memory_report.json) ·
[Физические поколения](../../../artifacts/lighting/allocator-rtgi-sweep-70ae2d0/rtgi-sweep-261123-060233-554/rtgi-sweep/memory/arm-receipt.json).

### Следующая интеграция

- `61bc1db`: подготовка C2/C3 после current instance и
  preprocess bindings. Диагностика показывает, сколько
  фактических phase items соответствуют admitted claims,
  и конкретную причину отказа по физическому draw. В
  первой Coastal записи cache claims имел min/median/max
  14/30/41. Даже 41 полностью подтверждённый прямой draw
  покрыл бы менее 0,9% команд C2 и 0,13% C3 при сохраняемой
  геометрии. Нужен повторно используемый точный каталог по
  актам публикации/отзыва residency, а затем независимая
  проверка масок и себестоимости фактически снятой работы.
  [Исправленный native witness](../../../artifacts/lighting/shadows/optical-c2c3/README.md).
- `cfaa50f`: опциональный hardware shadow для
  подтверждённой непрозрачной области основного глаза.
  Заимствует физические TLAS, поверхности, нормали и
  unknown volumes из GI. Не использует результат до
  подтверждения submission, space и page generation.
  Вне заявленной области, при неизвестном сегменте и
  несоответствии depth остаётся stock visibility.
  Native fixture проверяет physical rays и linear HDR для offscreen
  blocker и отзыва живого кастера. Это узкий RT pilot.
  [Команда и контракт](rt-sun/README.md).
- `eb55f3a`: подготовка приватной authored GI сцены и
  atlas параллельно readiness комнаты. Существующие gates
  остаются перед GPU trace и публикацией. Физическая
  инвентаризация наблюдает приватную allocation с её
  создания. Претензия на улучшение cut требует новой
  matched пары с `RayGroupAdaptive` и `RayGroupPrepared`.
  [Точный baseline и native ABBA](gi/WALL.md).
- `78ee845`: запуск AO capture валидирует разрешённый
  quality profile после VFS override. Добавлен CPU тест
  editor save → pack/loose → CLI. Смена пользовательского
  preset в живом renderer и последующий native restart
  остаются отдельной проверкой.
  [Аудит сохранения](../../../artifacts/lighting/settings-profile-launch/README.md).
- `b2d5f62`: four-tap half VBAO расширяет footprint
  вокруг собственного 2×2 блока, меняя ось по subpixel
  phase. Depth/normal gates и full path сохранены. Replay
  на точных GPU guides `70ae2d0` дал wide rock motion
  0,17609/0,17471 при лимитах 0,18164/0,17889. Оба
  разрешения прошли исходные пороги в replay. Требуются
  независимый нативный дубль, raw guide match и 0,45 мс.
  [Кандидат и пины](../../../artifacts/lighting/ao-contact/ALTERNATING_CROSS.md).

В сборке `b2d5f62` прозрачная фаза возвращала пару
entity/item из `IndexMap`. `b074949` берёт значения
того же физического phase без ключей. Выпуск
`b074949b3b12e5fda3f96d181e9a3866b9aa4cb1` снова
строится. Парсер нового последовательного native driver
и пины AO fixtures прошли preflight. Проверки идут после
успешной компиляции. Отдельные memory и quality артефакты
предыдущего выпуска сохранены.
[Сборка](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/build.log) ·
[Native driver](../../../artifacts/lighting/integration-base/run-b074949-quality.ps1).

### Нативная серия b074949

Release собран за 6:31. В первом CPU-прогоне прошли
327 viewer tests, три ignored и один отказ тестовой
сцены ray-draw. Изолированный fixture создал действительный
`MeshStream` и передал его в bind, но не установил
ресурс до нового точного LOD0 запроса.
`7b8e2e3` добавляет этот ресурс только тесту.
Повтор полного CPU suite на исправленном fixture остаётся
открыт. Тест сохранённого VFS quality profile прошёл.
Нативные сценарии используют исходный неизменённый
бинарник `b074949`.
[CPU](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/tests.log) ·
[Пин](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/binary.json).

- Физические C2/C3 D32 примеры снова прошли.
  [C2](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/overlay-c2.json) ·
  [C3](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/overlay-c3.json).
- На Coastal `B-261123-061821-839` 468 полных подготовок
  C2/C3, CPU median 1,924 мс. У C2 из 4 681 элементов
  реальной фазы пересечений с claims нет. В C3 из 32 964
  элементов совпали все предложенные групповые claims
  (14–41, медиана 32). Каждый отвергнут на effective
  shadow LOD. Повторных draw и overlay activation ноль.
  Файл точного caster witness теперь присутствует.
  Следующее направление — постоянные строго отзываемые
  claims по группам, затем представление атласа с проверкой
  фактического теневого LOD, alpha policy и оптики.
  [Нативный B](../../../artifacts/lighting/shadows/optical-c2c3/B-261123-061821-839/viewer.stderr.log).
- Hardware RT sun fixture на RTX 4070 Vulkan подтвердил
  actual packed offscreen blocker, lit control и linear
  HDR main pass. Receiver 0,17761 при control 0,63037.
  После live отзыва кастера поле выбора стало пустым и
  receiver 0,62988, контроль 0,63037. Это узкая область
  сертифицированных opaque LOD0 рисований. Цена «0,35 мс»
  в конфиге является admission estimate. Нужны GPU timing
  полных расходов и покрытие остальных режимов.
  [Linear HDR и ray witness](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/rt-sun/pixels/receiver.json).
- Нативная half VBAO quality прошла на 3440×1440 и
  960×720 без изменения порогов. Широкие half rock
  motion 0,176105/0,174704, alpha-hole motion
  0,063797/0,068450. Grass изменил 12 211 near pixels
  и ноль open samples. Малый rock motion 0,164908/
  0,162019. Simulated four-guide reconstruction на
  физических тех же frame/normal/depth inputs совпала
  с GPU с max abs 0,000489. Аналитические planar
  witnesses прошли. Inclusive GPU предел 0,45 мс
  всё ещё требует matched ordinary DLAA замера.
  [3440](../../../artifacts/lighting/ao-contact/ao-alternating-cross-3440/report.json) ·
  [960](../../../artifacts/lighting/ao-contact/ao-alternating-cross-960/report.json) ·
  [Raw guide replay](../../../artifacts/lighting/ao-contact/ao-alternating-cross-3440/guide-replay.json).

`7cebf27` подготовил native editor profile save/restart
через общий apply/save, с одним доказанным GPU-кадром и
теми же requested/effective значениями после четырёх
отдельных запусков. Сборка и native ещё нужны.
`fb4fc8d` добавил точную GPU attribution реального
overlay encode с cascade, atlas generation, raw ticks
и submit scope. Partial draws учитываются по фактическим
командам. Лог без физического интервала остаётся
`unobserved`. Пять тестов редьюсера прошли; runtime
код требует сборки и positive pass.
[Profile witness](settings/verify_profile.ps1) ·
[Отрицательный overlay ledger](../../../artifacts/lighting/shadows/optical-c2c3/B-261123-061821-839/overlay-ledger/report.json).

Обе GI серии записаны на одном `b074949`.
`RayGroupAdaptive` и `RayGroupPrepared` сохранили HDR
transfer и точное владение во всех arms. В контроле
Turned 264,0–281,3 мс, Reopened 276,2–277,2 мс.
Prepared дал 246,5–247,4 и 241,8–243,0 мс. На всех
четырёх arms проходят первые 250 мс и 1 с устойчивости
этого fixture. Private scene подготовлена за 43,3–48,2
мс, физический atlas за 59,4–64,3 мс. Обычный
admission перед GPU остаётся 126,3–131,8 мс, стабильные
восемь отсчётов достигнуты не позднее 597,5 мс.
Это приёмка восстановления в editor wall / portal
условиях. Стоимость и покрытие движущегося открытого
GI по всему пакету требуют отдельного evidence.
[Adaptive](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/gi-RayGroupAdaptive/comparison.json) ·
[Prepared](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/gi-RayGroupPrepared/comparison.json) ·
[Стадии](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/gi-stages.log).

Frozen contact захват закончился с viewer exit 0.
PowerShell раскрыл один `--forward` как набор символов
вызова Python. Более существенный предел raw: сравнение
layout descriptors принимало отличающуюся debug label
за несовместимый layout, поэтому compiled-off отсутствует.
В раннем opaque receipt ещё нет terrain, в transparent
виден actual water pipeline. Для замера требуются
ready-frame draw receipts и действительно отключённая
permutation всех заявленных путей.
[Native exits](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/exits.json) ·
[Contact log](../../../artifacts/lighting/integration-base/release-b074949b3b12e5fda3f96d181e9a3866b9aa4cb1/quality-261123-061819-187/contact-three-phases/viewer.stderr.log).

После нативной AO quality запущены два встречных блока
matched AO/contact на том же `b074949` при 3440×1440
DLAA без guide export. Анализ сохраняет prepass,
dedicated AO и применение в shading, а также повторы
off/off и both/both.
[Конфиги matched серии](../../../artifacts/lighting/ao-contact/budget-alternating-b074949/inputs.json).

Оба блока, 12 captures, завершились с native exit 0.
Confirmed dedicated SSAO в шести AO arms p95
0,22938–0,23040 мс, reconstruction p95 0,10342–0,10445.
Расхождение p95 effects union среди одинаковых повторов
достигает 0,84992 мс. Оно перекрывает целевые 0,45 мс AO
и 0,15 мс contact. Редьюсер оставляет оба inclusive
результата `unresolved` и сохраняет разложение. Прямой
вывод о цене normal prepass и применения в shading
из разных запусков недопустим. Следующая проверка
использует замороженные физические входы.
[Native AO/contact cost](../../../artifacts/lighting/ao-contact/budget-alternating-b074949/report.json).

### Продолжение после b074949

`9e12af7` исправляет native contact probe и launcher.
Совместимость определяется физическим списком entries,
с удалением только contact binding 16. В каждом принятом
submission проверяются действительно выданные terrain и
authored-water draw. Прежний архив содержал 113 ready
строк со всеми enabled/steps-zero arms и ноль
compiled-off. Специальный контроль запаздывающей
компиляции теперь не считает пустую фазу измерением.
[Инструменты contact](../../../artifacts/lighting/ao-contact/contact-trace-frozen/FORWARD.md).

`5399bd2` и `397cd60` кэшируют доказанное членство
opaque groups по фактическому lease страницы, mesh
readiness и порядку pose. Проверка перед draw видит
текущую физическую группу. Родитель и материал сверяются
с текущей фазой. Снятое владение блокирует claim сразу,
память возвращается продолжимой очисткой под time
budget. Обновления mesh inventory не перезапускают
весь каталог на каждом кадре. До native имеем source
и unit evidence заявки, не результат по кадрам.
Подсчёт родственного B обозначил 1 954 потенциальных
C3 exact LOD0 группы и 7 927 дополнительных групп с
более грубым effective shadow mesh. Для последних
нужны подготовленное эквивалентное представление и
независимый оптический допуск. Штатная карта остаётся
до принятого качества и полного бюджета.

Следующий combined release
`397cd604ed00542721facc037e184cefe94f0b5b` запущен.
Сначала CPU suite с repaired ray-draw fixture, затем
по свободному слоту native contact, C2/C3 membership
с полными D32/lease/LOD receipts, и отдельный editor
profile save/reopen/pack/loose witness. Новые проходы
оплачиваются их собственными таймерами. Общая приёмка
Balanced, Hybrid и RT Quality остаётся открытой.
[Новая сборка](../../../artifacts/lighting/integration-base/release-397cd604ed00542721facc037e184cefe94f0b5b/build.log).

### Интеграция после 397cd60

Первый выпуск остановился до линковки viewer. Ошибки
относились к ключу `MainEntity`, публикации shadow revision
во время mutable обхода и оставшемуся старому модулю, который
вызывал удалённый API. `c6dff13` выводит публикацию ревизии
за пределы обхода, использует точный ключ и удаляет обход,
который уже был заменён кэшем и не имел вызовов.
[Диагностика компиляции](../../../artifacts/lighting/integration-base/release-397cd604ed00542721facc037e184cefe94f0b5b/build.log).

`4f6cd0b` добавляет парный RT sun capture и контроль с тем
же GI. Снятые интервалы связываются с actual queue submit,
camera, generation и HDR samples. Учитываются cold BLAS/TLAS
общего GI, отдельные ray dispatch и reset, CPU/driver границы
отчёта не расширяются. Два Python-теста, включая отказы на
неподтверждённых и несовместимых receipts, прошли. Нативный
парный замер требуется. Целевой выпуск
`4f6cd0b6080a79ea30658cbd8745a14436f00d49` запущен с
отдельным пином. После CPU suite в него последовательно
входят физические D32 и optical ledger, contact с реально
выданными draw, profile round trip и парный RT sun.
[RT sun runner](rt-sun/README.md) ·
[Следующая нативная серия](../../../artifacts/lighting/integration-base/run-4f6cd0b-quality.ps1).

Дальнейшая проверка C3 использует фактический selected
mesh/index range, включая смешанные tier одной семьи,
с контролями неверного LOD и off-camera membership.
Включение AO как full-budget решения ждёт matched
проверки shader application и вклада normal prepass.
Доля fog/atmosphere требует общего физического ledger
со stable aerial, quarter fog и environment reuse.
У трёх текущих Coastal pack indexes нет authored local lights.
Spotlight остаётся отдельным проверяемым fixture.
[Effective LOD](../../../artifacts/lighting/shadows/optical-c2c3/effective-lod.md).

### Нативные проверки 4f6cd0b

Release и CPU suite прошли. 331 viewer test, 22 world
test, три ignored. Старый ray-draw fixture после
исправления прошёл. В той же нативной серии первый
отказ изолированных overlay C2/C3 вызван тем, что
положительный fixture задавал cull none, тогда как
текущий runtime строго принимает back-face culling.
`ed98a2d` меняет только positive fixture material.
Оба повторных физические D32 сравнения и проверки
stale/aliased ресурсов прошли с точным новым пином.
[CPU](../../../artifacts/lighting/integration-base/release-4f6cd0b6080a79ea30658cbd8745a14436f00d49/tests.log) ·
[Коды первого прогона](../../../artifacts/lighting/integration-base/release-4f6cd0b6080a79ea30658cbd8745a14436f00d49/quality-261123-064258-662/exits.json) ·
[Новые C2](../../../artifacts/lighting/integration-base/overlay-fixture-ed98a2dbb83b299c71efdaca832369acbcdbf8c1/c2.json) ·
[Новые C3](../../../artifacts/lighting/integration-base/overlay-fixture-ed98a2dbb83b299c71efdaca832369acbcdbf8c1/c3.json).

- Coastal B с новым кэшем дошёл до 21 789 групп и
  1 480 страниц, charged 12 978 864 Б. Второй проход
  публикации потратил суммарно 36,96 мс CPU в
  148 updates. На 40 подготовленных кадрах два
  слоя имели до 768 и 1 661 физически допустимых
  исключений. Ни одна попытка не активировала выборку.
  `CpuBudgetExhausted` остановил replay. Ledger
  подтвердил 40 C2 и 39 частичных C3 pass, p95
  соответственно 5,528 и 1,445 мс. Это потраченная
  GPU работа, которая остаётся даже при успешном
  штатном fallback. Оптическое переключение и 1,60 мс
  по-прежнему открыты. Переподготовка полного phase
  и повторная отрисовка являются следующими bottleneck.
  [B](../../../artifacts/lighting/shadows/optical-c2c3/B-261123-064340-283/viewer.stderr.log) ·
  [Physical submit ledger](../../../artifacts/lighting/integration-base/release-4f6cd0b6080a79ea30658cbd8745a14436f00d49/quality-261123-064258-662/overlay-ledger/report.json).
- Frozen contact измерил 46 и 45 подтверждённых
  submissions по двум порядкам с одинаковыми текущими
  deferred, terrain и authored-water draws. Полный
  p95 enabled vs compiled-off 0,14131 / 0,13158 мс,
  с repeat spread 0,16230 / 0,15104. Сырые результаты
  ниже 0,15 мс, запас до границы не доказан.
  [Contact](../../../artifacts/lighting/integration-base/release-4f6cd0b6080a79ea30658cbd8745a14436f00d49/quality-261123-064258-662/contact-three-phases/contact-trace-report.json).
- Четыре отдельных Vulkan процесса подтвердили один и
  тот же balanced-derived custom профиль после editor
  save, restart и pack + loose override, включая 21
  contact step, фактически применённый Half VBAO и
  положительный submitted main-eye depth. Неизменность
  исходного sunlight, pack catalog и source hashes
  проверена, stale observation при save отброшен.
  [Profile round trip](../../../artifacts/lighting/integration-base/release-4f6cd0b6080a79ea30658cbd8745a14436f00d49/quality-261123-064258-662/editor-profile/comparison.json).
- RT cost reference остановился на неверной предпосылке
  сравнения после снятия кастера. До мутации GI publication
  замещал diffuse, даже при диагностическом probe intensity
  0. После мутации общий GI результата отозван, reference
  HDR сменился с 0,52295/0,54150 на 0,62988/0,63037.
  `417eb57` сравнивает отдельно pair held и pair withdrawn
  с физическим GI binding на том же frame, сохраняет
  обычный no-cost HDR witness и требует отсутствия
  stale direct ray после отзыва. Повтор парного замера
  ещё нужен. [Reference log](../../../artifacts/lighting/integration-base/release-4f6cd0b6080a79ea30658cbd8745a14436f00d49/quality-261123-064258-662/rt-sun-cost/reference.log).

После нативной серии в рабочую ветку вошёл
`e740786` — frozen AO application, и `2e4dc16` —
mixed-tier C3 fixture с действительным selected range.
`8c09ce9`/ `2b2a49f` добавляют authored sun, live
edit/undo без пересоздания placement, cook/loose
и ownership источников освещения. Только формат sparse
user edit layer меняется до v8 и проверяет отказ v7.
Существующие записи authored scene, pack и quality
не меняли, данные пользователя не переписывались.
[AO application](../../../artifacts/lighting/ao-contact/AO_APPLICATION.md) ·
[Mixed D32](../../../artifacts/lighting/shadows/optical-c2c3/mixed-tier-native.md) ·
[Authored sun](../../../artifacts/lighting/authored-sun-edit/README.md).

Парный стоячий замер 16 с на `4f6cd0b` прошёл
порог покрытия. p95 fog + atmosphere снизился с
0,548864 до 0,370688 мс, на 241/241 и 244/250
подтверждённых строках соответственно. На B не было
warm LUT/capture/filter, максимум наблюдавшегося окна
обновления пакета 5,133312 мс. Точное оптическое
сравнение открыто. В коротком snap два западных cut
дали наблюдаемый минимум 20,06–20,07 мс на физический
пакет с 19,18 мс теней. Все девять quarter-fog
проверок прошли. Fixed Fresh/Reuse отличаются на
один display RGB code в 3 375 пикселях. Из них 3 366
на воде, время волн в обычном spawn capture не
зафиксировано. Нужны повторы A/A и B/B с фиксированным
окружением. [16 с](../../../artifacts/lighting/volumetric-inclusive-397cd60/stationary-16s-4f6cd0b-observed/report.json) ·
[Разбор повторов](../../../artifacts/lighting/volumetric-inclusive-397cd60/FOLLOW_UP.md).

CPU на точном `2b2a49f` дал 29 из 29 world portal tests.
Cook дал 7 из 8. Новый тест authored sun сравнил короткую
сериализацию чисел с промотированным представлением f32
в JSON Value. `4a8dda6` читает сохранённые числа как f32
и сравнивает биты. Независимая pack/loose проверка
сохранена. Повтор cook прошёл 8 из 8.
[World](../../../artifacts/lighting/authored-sun-edit/cpu-2b2a49fdfac0b41a53289334a030409432f77ace/world.log) ·
[Первый cook](../../../artifacts/lighting/authored-sun-edit/cpu-2b2a49fdfac0b41a53289334a030409432f77ace/cook.log) ·
[Повтор cook](../../../artifacts/lighting/authored-sun-edit/cpu-4a8dda6fc76e6e105a83a9d28d8d8921bd8dcc3f/cook.log).

### Общая сборка после 4a8dda6

`cbd4764` записывает обе optical C2/C3 карты и
разрешающий receiver copy в один отдельный encoder.
Если один слой или финальная проверка не проходят,
encoder отбрасывается перед submit. CPU запись при
этом оплачивается. При принятии пара имеет один
raw GPU интервал. `2e9e293` наблюдает обычный проход
отражённой камеры и разделяет физические команды,
draw skip и успешный no-op. Повторного использования
старого слоя эта проверка не включает.
[Atomic overlay](../../../artifacts/lighting/shadows/optical-c2c3/atomic-overlay.md) ·
[Mirror draw receipt](MIRROR_SHADOW_RECEIPT.md).

`42f307c` добавляет исходники Bevy Core Pipeline 0.20.1.
50 файлов сверены побитово с архивом Cargo и его SHA-256.
Это сохраняет исходные пробелы upstream. Отдельные
функциональные diff checks прошли. `488a844` добавляет
контроль forward/deferred prepass с действительными
attachment и normal-off pipeline. Первый build
остановился на выводе типов closure, сравнении enum и
времени жизни guard у callback submit. `68379d4`
исправляет эти три ошибки. `2a09981` добавляет контроль
AO/normal shader application на тех же кадрах,
`495b67e` фиксирует время волн у optical witness и
позволяет задать более длинные западные snap holds.
Прошли 6 reducer tests графа и 4 RT cost reducer tests.
[Первый build](../../../artifacts/lighting/integration-base/release-488a844c2045e651569f3143918467ed37d6611d/build.log) ·
[Следующий build](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/build.log) ·
[AO](../../../artifacts/lighting/ao-contact/NORMAL_PREPASS.md) ·
[Оптическая серия и snap](../../../artifacts/lighting/volumetric-diagnostic-495b67e/README.md).

### Нативная серия 495b67e

Release собрался за 6:54. Из 338 viewer tests прошли
333, два editor widget failures, три ignored.
Один тест ожидал версию 7, второй попадал в обрезанный
Undo в 960×600 после появления секции Authored sun.
Исправление fixtures `b1c955c` ждёт повторного теста.
Нативный контур запускался с фиксированными бинарями
`495b67e`, отдельно от этих CPU failures.
[Build](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/build.log) ·
[CPU](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/tests.log) ·
[Native exits](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/exits.json).

- Два прямых D32 overlay fixture прошли с нулём
  отличий полного контрольного слоя, четырьмя
  отброшенными командами и нулём изменений вне
  разрешённой области. Четыре смешанных C3 arms
  проверили действительные диапазоны L0/L2 исходным
  углом и при 5°. Положительные D32 совпали, неверные
  tier/range изменили 188–250 слов только в области
  затронутого кастера.
  [C2](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/overlay-c2.json) ·
  [C3 при 5°](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/mixed-c3-five-degrees-wrong-tier.json).
- Отражённый stock C2 наблюдался после фактического
  submit. У него две прямые команды, один skipped
  tuple, один successful no-op. Lit/occluded,
  scissor и второй eye прошли. Экономию повторного
  растера этот тест ещё не измеряет.
  [Receipt](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/mirror-shadow-receipt.log).
- Парный RT тест прошёл на одинаковом активном GI.
  Линейный HDR заблокированного пикселя 0,52295
  → 0,07092. Контроль в held и оба withdrawn HDR
  совпали. Held ray p95 0,008192 мс на 178 rows,
  reset 0,00512 мс. Маргинальный camera p95
  +0,01024 мс. Объём покрытия 96×16 в packed room,
  производственная RT Quality шире.
  [RT cost](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/rt-sun-cost/cost.json).
- Замер полного AO из одних и тех же submissions:
  67/66 строк, 0,54374/0,51610 мс p95, с spread
  0,64512/0,71014 мс. Стоимость normal attachment
  0,26522/0,24371 мс, dedicated 0,22118, combined
  shading 0,05990/0,05069. Доля 0,45 мс не пройдена.
  Проверяем, может ли существующий depth дать
  геометрические normals с сохранением тонких
  препятствий, травы, склонов и устойчивости.
  [Inclusive AO](../../../artifacts/lighting/integration-base/release-495b67e1ba9be2152a36c01e346319ac1f9bf719/quality-261123-071305-516/ao-inclusive/ao-inclusive-report.json).
- Новый Coastal B подготовил 77/79 строк private
  atlas. Две GPU стадии с просветом между compute
  и raster заняли 268,416 и 276,768 мкс при расчёте
  127,581 и 267,245. Строки отозваны до использования
  и больше не запланированы. Current guarded footprint
  остался неполон весь hold. Нет ни одной попытки
  atomic replay, так что live absence verifier
  корректно отклонил контроль. Для повторного ввода
  нужна восстанавливаемая публикация плиток в том
  же времени кадра, с сохранением pending fallback.
  [Live B](../../../artifacts/lighting/shadows/optical-c2c3/B-261123-071331-139/viewer.stderr.log) ·
  [Пустой контроль](../../../artifacts/lighting/shadows/atomic-encoder-ledger/native-495b67e/atomic-overlay.json) ·
  [Отрицательный 4f6cd0b](../../../artifacts/lighting/shadows/atomic-encoder-ledger/negative-4f6cd0b/atomic-overlay.json).
- Fixed spawn A1/B1/B2/A2 с нулевым wave time
  закрыл строгий RGB gate. Во всех шести сравнениях
  ноль изменившихся кодов на 3440×1440. Scope —
  final display этого ракурса, linear HDR не измерен.
  В работе native snap B/A с западными hold 16 с
  и восточными 8 с, для покрытия 120/97% на hold.
  [Fixed optical](../../../artifacts/lighting/volumetric-diagnostic-495b67e/native-495b67e/optical-report.json) ·
  [Snap log](../../../artifacts/lighting/volumetric-diagnostic-495b67e/native-495b67e/snap-native.log).

Повторный snap B/A завершён на `495b67e`. Все шесть
наблюдавшихся holds достигли 16/8 с и дали полное
покрытие. B — 1 984 hold и 5 cut, A — 2 014 hold
и 5 cut. Fog + atmosphere p95 0,543744 → 0,368640 мс.
У B только два кадра обновления превысили 6 мс.
Оба западные cut, 19,656 и 19,653 мс нижней границы
пакета. В худшем из них fog + atmosphere 0,557 мс,
aerial LUT update 0,180 мс. Порог 6 мс на cut не пройден.
Первый редьюсер выбрал одноимённый Python модуль
другого fixture. Повтор вызвал пинованный модуль
по пути, проверил исходные хеши и завершился с exit 0.
[Snap report](../../../artifacts/lighting/volumetric-diagnostic-495b67e/native-495b67e/snap-observed-replay/report.json) ·
[Reducer receipt](../../../artifacts/lighting/volumetric-diagnostic-495b67e/native-495b67e/snap-observed-replay/reducer-receipt.json).

В следующую общую сборку вошли `80feab0` (v8 и
clipped controls в editor fixtures), `5191cc8` и
`9f71697` (независимая проверка atomic submit и
app frame в самом пакете timing), `a70861c` (захват
действительных диапазонов во время stock shadow
preparation), `0c4bf80` (нативный sun edit/save/cook
round trip), `3148f50` и `5f1ca96` (вклад одного
авторского spot в traced GI), `8cab478` (частная
резидентность только подтверждённых отражённых C2/C3).
Шесть тестов независимого atomic verifier и восемь
Python GI тестов прошли. Новым путям нужны натурные
контроли. Рассчитываем отдельно residency и новую
стоимость mirror copy/refresh, spot source edit и raw
pair ledger. Известный отказ двух tile rows требует
восстанавливаемой повторной заявки в исходном GPU
бюджете и после освобождения прежнего слоя.
[Retained shadow](../../../artifacts/lighting/shadows/optical-c2c3/retained-phase.md) ·
[Local spot GI](gi/LOCAL_SPOT.md) ·
[Mirror depth](MIRROR_SHADOW_RECEIPT.md).

### Нативная серия dbf3749

В `8be5bf6` при объединении функций Bevy изменилась
сигнатура обхода unbatchable. `7efb1d1` исправил вызов,
следующая сборка выявила повторное перемещение значения
ошибки в C2/C3. `02c687b` устранил её без смены
условий допуска. `bf267ae` проверяет фактический
bound depth view на совпадение с точным слоем.
`14847d5` добавляет half VBAO из D32 с сохранением
обычных геометрических нормалей для других режимов.
`dbf3749` повторно планирует корректно отклонённую
плитку после подтверждённого освобождения старого
GPU lease. При повторе нужны актуальный источник и
новый Clear в том же ограничении времени и памяти.
[Сборка с ошибкой](../../../artifacts/lighting/integration-base/release-7efb1d14bb410f04e8287b17d1b2a1cb50798897/build.log) ·
[Повтор плиток](../../../artifacts/lighting/shadows/optical-c2c3/timing-recovery.md).

Release `dbf3749` собрался за 8:30. Один тестовый
инициализатор Tag ещё не передавал новый app_frame.
`b4bdb5a` поправил тестовый вход, обычный код release
не меняет. Повтор CPU идёт отдельным пином.
[Build](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/build.log) ·
[Первый test build](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/tests.log) ·
[Native exits](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/exits.json).

- Обе нативные retained C2/C3 проверки прошли.
  Каждая зафиксировала 204 Б captured preparation,
  совпадающий полный D32 и четыре отброшенные команды.
  Четыре смешанных C3 теста со старым углом и 5°
  снова прошли. Сохраняются отрицательные tier/range.
  [C2](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/overlay-c2.json) ·
  [C3](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/overlay-c3.json).
- В Coastal B атлас достиг 79/79. 262 подтверждённые
  стадии в 193 исходных кадрах, ни одного реального
  timing miss для нового retry. Наибольшая сумма
  их собственных inclusive stage timestamps в кадре
  0,709536 мс, без дополнительных uploads и прочих
  подсистем. Резерв active stock не подавлялся.
  Не дошло до вызова atomic replay. 75 переходов
  диагностики на отсутствие current preparation,
  66 на превышение C3/устаревание и 11 на C2.
  Пример frame 415 — 22 678 из 32 964 C3 команд
  номинированы по mesh bin, 921 308 Б capture и
  1 401 мкс enclosing stock preparation. Точный
  raw verifier зарегистрировал кадры по app_frame,
  но не мог признать нулевое число попыток проверкой
  атомарного отказа. На очереди сокращение горячего
  capture и проверка masked current material.
  [Coastal](../../../artifacts/lighting/shadows/optical-c2c3/B-261123-103345-245/viewer.stderr.log) ·
  [Физический join](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/atomic-overlay/atomic-overlay.json).
- Mirror retention stage 34: current stock shadow
  receipt и lit/occluded/scissor контроли прошли,
  затем 30 unsupported и ни одного qualified.
  Stock opaque StandardMaterial может привязать bind
  group в зарегистрированном prepass tuple, даже если
  физический pipeline не имеет fragment stage.
  Пилот допускает только данный stock vertex shader.
  `73f8326` устраняет противоречивый veto, сохраняя
  точный bind ID в ключе. Требуется повтор с теми же
  shadow invalidation и image gates.
  [Mirror](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/mirror-retention.log).
- Vulkan smoke depth-VBAO сформировал native AO и
  matching guides в кадре 97 при 960 × 720.
  Проверка 673 654 lit и 4 302 contact-dark дала
  положительный контроль исполнения шейдера.
  Полное качество двух разрешений и 0,45 мс ждут
  следующих native arms.
  [Smoke](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/depth-ao-smoke/smoke.json) ·
  [AO protocol](../../../artifacts/lighting/ao-contact/DEPTH_NORMALS.md).
- Нативный authored sun round trip прошёл. Четыре
  процесса и actual submitted live frames 34,38,42,46.
  Направление/интенсивность после edit, undo, redo
  и durable save привязаны к одному light/root и
  placement revision. Packed и cooked-loose reopen
  совпали с сохранённым солнцем и отдельным
  custom quality override. Source hashes сохранены.
  [Round trip](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/editor-proof/comparison.json).
- Spot GI прошёл 12 процессов ABBA на трёх
  packed вариантах. Открытый трассируемый донор
  изменил R в linear HDR на 0,018005–0,018250
  по восьми DLAA фазам, blocked/off-cone и outside
  дали точный ноль. После реальных мутаций first
  qualified 148,8–236,6 мс и восьмая фаза
  323,7–585,8 мс. Максимум отдельной GPU партии
  0,026624 мс. Это конечный hard spot одного
  сцено-владельца. Другие источники, полная
  стоимость GI и открытая сцена остаются в работе.
  [Spot report](../../../artifacts/lighting/integration-base/release-dbf37495f16526d23dfbea0e5e1d5fa3453d38a5/retention-quality-261123-103208-942/gi-spot-proof/comparison.json).

### Повтор зеркала и depth VBAO

CPU `b4bdb5a` подтвердил 341 viewer test, три ignored,
22 world unit, 29 portal lab и 8 cook editor tests.
Оба исправленных widget tests и тесты lease/retry
прошли. Тот же набор повторно прошёл на release
`83fa808` с `794d155` и измерительным receipt
фактического D32 geometry input.
[CPU b4bdb5a](../../../artifacts/lighting/integration-base/cpu-b4bdb5ad30212ff956d3d969df185fce349764d8/tests.log) ·
[CPU 83fa808](../../../artifacts/lighting/integration-base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/tests.log).

Mirror на `83fa808` прошёл stock receipt с sibling
slice negative и все stages 34–43. После изменений
поз, mesh bytes, source и camera/sun восстанавливается
корректный слой. Маска оставалась на stock. В конце
11 captures и 106 restores на каждом слое, без
отказов по copy allowance в этом headless fixture.
На Coastal ещё нужны реальные время и покрытие
слоёв со смешанным набором кастеров.
[Mirror log](../../../artifacts/lighting/integration-base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/depth-vbao-mirror-261123-104710-067/mirror-retention.log).

Depth VBAO на `83fa808` прошёл native image,
guide replay и геометрические проверки на 960×720
и 3440×1440. Включались terrain slope, alpha,
grass и rock under reprojection. В cost 3440×1440
с native DLAA физическое отсутствие normal attachment
подтверждено. 205/205 строк на порядок, inclusive
p95 0,58726/0,68045 мс. Dedicated увеличился
с 0,22118 до 0,28570 мс. В opaque повтор одного
режима даёт p95 0,343–0,567 мс, при медиане
парной разницы 0,026–0,027 мс. Статус бюджета
`unresolved_repeat_spread`; измеренный p95 выше
0,45 мс. Сравнить условия exact opaque replay
и снизить его вариативность на подтверждённой работе,
не убирать хвосты из приёмочного набора.
[960](../../../artifacts/lighting/ao-contact/ao-depth-normals-960/report.json) ·
[3440](../../../artifacts/lighting/ao-contact/ao-depth-normals-3440/report.json) ·
[Cost](../../../artifacts/lighting/integration-base/release-83fa808055c1bfd87acfd10f99cf2af93b32d1ce/depth-vbao-mirror-261123-104710-067/ao-cost/ao-depth-normals-report.json).

На текущую ветку перенесены `47d8d44` (физическая
атрибуция atlas tile и точные receiver upload bytes),
`f36134c` (переиспользование подготовленных stock bin
ranges и замер только дополнительного seal),
`e75fc16` с `6b08dfc` (live masked material,
texture-mip и LOD receipt), `adcc17a` и `bb2c35d`
(elapsed приоритизация local spot и независимый
authored GI intent), `a738f14` (границы unknown у
skinned в существующем mounted GI). Новым сценариям
нужны точные release и native checks. Переключение
local shadows пока бинарное, stock spot продолжает
отрисовывать допущенные карты каждый кадр.
`a9a4187` / `3a764c2` сохраняют отражённый
stream demand даже при холодном или отозванном
источнике. Камера рефлексии создаётся или снова
включается после подтверждения точного eye/root
и committed near terrain. Нужен тест реального
переключения и восстановление по бюджету возраста.
11 Python ledger и atlas verification tests прошли.
[Masked receipt](MASKED_SHADOW_RECEIPT.md) ·
[Local slots](LOCAL_SPOT_SHADOWS.md) ·
[Skinned](gi/SKIN.md).

### Release ceb6740 и следующая интеграция

Первая сборка `bc5d1fa` выявила пропущенный импорт
`ModelSlots`, приватное поле `ShadowAllocation` и
новое прямое обращение к `bytemuck` без зависимости.
`ceb6740` исправил их и собрал release с Vulkan/DLAA.
В `7ca4869` тестовые входы приведены к контрактам
асинхронного digest и параметров skin. Release CPU
прошёл 348 тестов viewer, 22 world, 29 portal lab и
8 editor round trip. Три теста viewer остаются ignored.
[Пин release](../../../artifacts/lighting/integration-base/release-ceb6740280da1d4278f1a8f2031eb50cbc17b039/binary.json) ·
[CPU](../../../artifacts/lighting/integration-base/cpu-7ca4869aec23408c7ed6563d7995fc15f5f528bb/tests.log) ·
[Portals](../../../artifacts/lighting/integration-base/cpu-7ca4869aec23408c7ed6563d7995fc15f5f528bb/world-portal-lab.log) ·
[Editor](../../../artifacts/lighting/integration-base/cpu-7ca4869aec23408c7ed6563d7995fc15f5f528bb/cook-editor.log).

На `ceb6740` снова прошли два D32 overlay и четыре
mixed-tier C3, включая неправильные диапазоны при 5°.
Coastal B достиг 79/79 строк private atlas без timing miss.
В горячем seal C3 p95 1 мкс и 964 Б на кадр. Общее
подготовление пары p95 2,944 мс, включая проверку
покрытия и retained диапазонов. 368 кадров начали запись
пары. Все исчерпали 3,5 мс на запись тысяч оставшихся
stock calls. Наблюдались 367 подтверждённых отказов
до отправки и один pending при завершении. Передача
пары на GPU и её бюджет пока не подтверждены.
Наблюдатель atlas физически связал 262 из 263 GPU jobs
с timestamp receipts, union 128,750592 мс за весь
прогон. Загрузка receiver table и selection составила
3 850 752 и 2 944 Б. Время самих queue writes неизвестно.
[Native cases](../../../artifacts/lighting/integration-base/release-ceb6740280da1d4278f1a8f2031eb50cbc17b039/retention-quality-261123-110233-985/exits.json) ·
[Atomic pass](../../../artifacts/lighting/integration-base/release-ceb6740280da1d4278f1a8f2031eb50cbc17b039/retention-quality-261123-110233-985/atomic-overlay/atomic-overlay.json) ·
[Atlas](../../../artifacts/lighting/integration-base/release-ceb6740280da1d4278f1a8f2031eb50cbc17b039/retention-quality-261123-110233-985/atlas-attribution/atlas-attribution.json).

Одиннадцать spot запусков `ceb6740` завершились штатно.
Левый и правый one-plane выбрали западный и восточный
свет соответственно. D32 backing содержал 2/3/4
слоя у zero/one/two. Portal сменил room root и создал
новый экземпляр источника после readmission. Fog
удержал выбранного донора. Проверка подготовленного
shared pass выявила обход `ViewLightEntities`,
который содержит только directional views. `8f585c8`
связывает фактического владельца shared spot view.
Контроль изображения при EV100 8 опустил медиану зон
до двух кодов luma. Нужен повтор с независимой
литой областью и сохранением порога контраста.
[Native spot](../../../artifacts/lighting/integration-base/release-ceb6740280da1d4278f1a8f2031eb50cbc17b039/local-spot-native/exits.json).

В рабочую ветку перенесены `a12f820` (проверка loose,
pack и paged skin), `6118df5` (баланс AO на восьми
физически подтверждённых DLAA фазах), `1030129`
(те же stock mesh и mip в sparse D32 для spruce и oak),
`95ab137`–`238d66d` (физическая отправка stock mirror
и pinned A/B) и `4585429` (opt-in spot fade после
подтверждённой записи конкретной карты). Все варианты
требуют native проверки. Для плотной пары C2/C3
следующий участок — сократить обработку retained draw
без изменения её текущего покрытия и временного лимита.

Skinned GI на `ceb6740` прошёл все 36 запусков ABBA.
Loose и pack дали одинаковый RGB вклад (9, 9, 7)
при свободном пути и (2, 3, 3) при пересечении
envelope. В paged все восемь DLAA фаз сохранили
0,022217–0,022888 linear HDR при свободном пути и
0,005249–0,005493 при пересечении. Измеренный вклад
донора 34,97–35,34 при независимом прогнозе 34,97.
Во всех layouts три жёстких продукта и 36
треугольников остаются в AS, skinned размещение
даёт одну область unknown. Это доказательство
консервативного покрытия и остаточного вклада.
Трассировка деформированных треугольников ещё открыта.
[Native skin](../../../artifacts/lighting/integration-base/release-ceb6740280da1d4278f1a8f2031eb50cbc17b039/skin-native/comparison.json).

Общая сборка `52f64c0` прошла изменённый Bevy PBR
и остановилась в sparse D32 viewer на двух несовпадениях
Bevy и wgpu `BufferSlice`. Sparse pass теперь использует
срезы через тот же wgpu API, что и основной tile producer.
Новый build отделён от следующего изменения hot path
валидации. Preflight для AO, pinned mirror arms и двух
углов D32 проверил исходные конфиги и пакеты.
[Первая сборка](../../../artifacts/lighting/integration-base/release-52f64c0d9f6eaa1ae141d88a8e2f596cd0fee5b1/build.log).

### Нативные проверки 864d3be

Release Vulkan/DLAA собрался за 2:25. Прошли 350
viewer tests (три ignored), 22 world, 29 portal lab
и 8 cook editor. Нативные retained D32 C2/C3,
четыре mixed LOD и headless mirror retention прошли.
Mirror закончил с 11 captures и 106 restores на слой
в fixture. Это отдельная сцена с одним пригодным
статическим участком на слой.
[Release pin](../../../artifacts/lighting/integration-base/release-864d3be09d924a7022fe1cf86291e7d299fdf485/binary.json) ·
[Native exits](../../../artifacts/lighting/integration-base/release-864d3be09d924a7022fe1cf86291e7d299fdf485/retention-quality-261123-112949-903/exits.json).

Обе sparse Coastal D32 сцены отработали при исходном
21,768° и при 5°. Для spruce и paired oak все
четыре stock repeats и packed raster совпали побитно.
Проверка не принята. Spruce при 21,768°/5° дал ноль
записанных слов глубины и 47/75 отверстий относительно
opaque. Oak дал 200/100 записанных слов и ноль
отверстий, wrong range изменил 200/98. Terminal
mip не изменил ни одну из четырёх карт. Следующая
версия сначала проверит mixed coverage на выбранных
по cooked keys stock casters независимо от packed.
[Sparse D32](../../../artifacts/lighting/integration-base/release-864d3be09d924a7022fe1cf86291e7d299fdf485/masked-d32/comparison.json).

AO без normal attachment прошёл контроль баланса
из восьми физических DLAA фаз, 8–9 rows на ячейку.
142 paired rows и 142/142 same-shader placebo.
Inclusive p95 0,51814/0,57139 мс, dedicated p95
0,27341/0,30618. Оба одинаковых шейдера дали
абсолютный placebo p95 0,23706–0,37734 мс по
порядкам. Два incomplete recorder отмечены в сыром
отчёте. Статус `unresolved_repeat_spread`, бюджет
0,45 мс не подтверждён. Отдельный opt-in shared
staging guide уменьшает логические чтения, его
GPU длительность и качество ещё не измерены.
[AO](../../../artifacts/lighting/integration-base/release-864d3be09d924a7022fe1cf86291e7d299fdf485/ao-replay-control/ao-depth-normals-control-report.json) ·
[Shared guide](AO_TILED_GUIDES.md).

Coastal mirror ABBA дал 271/282/284/275
подтверждённых steady foreground кадров. Mirror p95
6,288384/6,363136/6,285312/6,392832 мс.
В каждом кадре оба дальних scissor raster оставались
в работе, mirror shadow p95 5,955584–6,067200 мс.
Отдельный census frame 505 внутри hold связан с
graphics queue 1, submission 1009. C2 записал
3 019 stock draws, 1 572 группы qualified opaque и
1 353 mask. C3 записал 21 882, 11 232 qualified
opaque и 10 528 mask. У донора не хватило bounds.
Это steady sea control без PresentMon. Нужны
правильное покрытие донора и оптическое доказательство
восстановления в кадре.
[Coastal A/B](../../../artifacts/lighting/reflections/mirror-ab-864d3be/view-cost.json) ·
[Live census](../../../artifacts/lighting/reflections/mirror-ab-864d3be/coastal-census-261123-112709-203/viewer.stderr.log).

На следующую сборку интегрированы `3d4f249` и `6585ca7`
для подготовки и записи retained rigid draws, `d5f90d0`
и `5429436` для выдержки, HDR и двусторонней смены
spot, `47cf37a` для измерения текущего planar fallback
и `2c07943` для shared AO guides. В live оптике
точная фаза и качество этих вариантов остаются
непроверенными.

В `8572b21` добавлена фактическая held skin pose
из Bevy palette для одного opaque actor в packed
комнате. Смена pose отзывает старую привязку в
extract и возвращает conservative bounds. Заморожены
18 входных файлов packed fixture. План нативной
проверки отделяет rest, 0,5 с, envelope и движение.
Сборка `8572b21` прошла Bevy и обнаружила один
неполный паттерн `BoundPlacement` в geometry route
после добавления ordinal. Route теперь берёт только
используемые поля. Повторная сборка нужна до GPU.
[Build log](../../../artifacts/lighting/integration-base/release-8572b2181c2b077aad7db9a5e596fa3f39b200ad/build.log) ·
[Pinned skin input](../../../artifacts/lighting/gi-skin/deformed-input-8572b21/pinned-inputs.json) ·
[Held skin](gi/DEFORMED_SKIN.md).

`f6382fa` прошёл viewer compile и остановился на
новом headless observer в примере water-reflection.
Исправлена сигнатура Bevy 0.20 `On<Add<Capturing>>`.
Проверка старых 36 skin captures выявила последнюю
цифру расхождения после переноса масштабирования
внутрь суммы oracle. Восстановлен старый порядок
арифметики без послабления сравнения pinned inputs.
Старый native bundle повторно принят. Новый
независимый расчёт даёт 106,36 для rest и 0 с, 125,99
для 0,5 с и 0 для envelope контроля.
[Headless build log](../../../artifacts/lighting/integration-base/release-f6382faf1bab11bcb2a7f099b43a9c7a88fffed2/build.log) ·
[New oracle](../../../artifacts/lighting/gi-skin/deformed-oracle-proof/control.json).

### Нативный release 9dbeb4a

Release собрался за 2:27. Viewer прошёл 352 теста,
три ignored. World 22, portal lab 29, editor cook 8.
CPU-проверка tiled AO повторно дала ровно те же
четыре donor words для всех 289 размеров до 17×17
и шести архивных снимков. GPU timing tiled AO
ещё нужен.
[Release pin](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/binary.json) ·
[CPU tests](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/tests.log).

Headless planar transition прошёл. Старое освещённое
отражение в app frame 390 связано с producer/receiver
revision 2. В frame 393 old producer ещё записывал
revision 2 при receiver revision 4, bind отсутствовал
и оба eye дали синий environment. В следующем frame
394 принята revision 4, основное отражение затенено,
второй eye сохранил environment. Graphics queue 1,
submissions 1, 7, 9. От cut до GPU completion
10,233 мс fallback и 19,579 мс current. Это
headless optical recovery без физического показа
и без проверки бюджета Coastal.
[Planar log](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/planar-transition.log) ·
[Six readbacks](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/planar-transition).

Все восемь headless A/B/B/A controls retained rigid
прошли для C2 и C3. Control получил ноль отличий
stock D32, разница с filtered overlay осталась
в сертифицированной области. Опция B разрешила два
rigid calls в overlay, A ноль, оба пути записали
те же 5/4 физических draws. Stale generation,
stock alias и forced second-encoder refusal
сохранили проверки. Так подтверждён малый fixture,
Coastal A/B/B/A с тем же 3,5 мс ещё идёт.
[Headless controls](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/retained-resolve-ab/controls.json).

Сверены точные release pins для deformed skin,
retained resolver и local spot optical. Пять
собранных GI alpha packs и 67 файлов перенесены
из временного каталога в устойчивый evidence root.
Alpha admission `e3f8729`, stock mixed D32
`2e4f2ce` и receiver census `cc2cfc2`–`0a347e5`
ожидают интеграции и нового release.
[Alpha fixture pin](../../../artifacts/lighting/gi-alpha/paged-native-inputs/pinned-inputs.json).

### Coastal resolver, held skin и локальный spot

На `9dbeb4a` завершён Coastal A/B/B/A.
Для одинакового cohort matching phase и исключений в
обеих картах подготовлено 4 681/32 964 calls,
из них исключено 2 140/1 954. При тех же 3,5 мс
число записанных до отказа C3 calls p50
1 007,5 / 6 590 / 6 586 / 1 128. В этой когорте
192/187/151/159 подтверждённых foreground попыток.
Полная серия дала 1 635 raw confirmed discards,
12 ожидавших raw receipt при выходе и ноль
подтверждённых отправок пары. Штатные C2+C3
потребляли 18,365–18,953 мс p95 в matched cohort.
Нужны гораздо меньший residual и устранение
повторного GPU raster. На очереди resident mesh
tier/mip owner и проверяемый packed masked draw.
[Matched cohorts](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/retained-resolve-ab/cohort-comparison.json).

На том же release все 16 deformed skin процессов
вышли штатно. Held poses добавили 160 треугольников,
ровно 8 353 Б чтения и 5 760 Б позиции. В обоих
повторах delta RGB для box / 0 / 0,5 с составила
(0, 0, 0) / (8, 8, 7) / (10, 9, 8). Оба held
варианта привязали фактический atlas generation 2.
В четырёх motion logs есть revoke generation 2 и
поздний bound conservative generation 3, но
полный gate отклонён из-за отсутствия raw
`skin_pose_raster_drop`. Общая albedo suppression
выполняется раньше atlas witness, нужно наблюдать
первый точный переход в текущем sampling path.
[Held optics](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/deformed-skin-native/held-optical.json) ·
[Motion gate](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/deformed-skin-native/comparison.json).

EV100 2 и выдержка 2 с дали восемь native spot
captures. Отдельные visible, linear HDR и
двусторонний fade редьюсеры прошли. Fog donor
перешёл ShadowedSpot → NoEligibleSpot и sun fog
продолжал исполняться, а PNG при конечном повороте
не получен до deadline. Callback наблюдал старую
дочернюю shared map без живой подготовленной
фазы. Нужен независимый текущий phase witness и
содержательный конечный camera exercise.
[Spot logs and images](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/local-spot-optical).

Tiled AO фактически привязал guides c
`normal_attachment=false tiled_guides=true`.
Первый B отработал без ошибки GPU, но не имел ни
одной foreground пары в hold. A1 и A2 прошли
свой replay gate. Запущен отдельный focused repeat
на тех же binary и config, прежняя серия сохранена.
[AO raw runs](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/ao-tiled-aba).

На следующий release перенесены `3810103` для
mixed stock alpha D32, `ce47f7c`–`c471e44` для
текущего mirror receiver census и `458d109` /
`4d1b55b` для paged alpha admission и native HDR.
Alpha input preflight прошёл для сохранённых пяти
packs. Native проверка этих исходников в очереди.

В повторной focused tiled AO серии A2–B–A3 все
три запуска дали 45/50 foreground samples и
полный баланс replay. Reconstruct p95
0,14029/0,14131 → 0,13210/0,13210 →
0,14029/0,14029 мс. Dedicated p95 у B
0,27238/0,28365 мс, в пределах разброса A.
Inclusive у B 0,46336/0,52787 мс, статус
`unresolved_repeat_spread`. Опция остаётся
экспериментальной.
[Focused comparison](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/ao-tiled-aba/focused-comparison.json).

В `6be9c08` retirement held atlas сохраняет
фактический eye/probe/atlas/texture/view от последнего
активного pre-camera frame. Тот же render frame
после revoke проверяется на ноль active aliases,
включая случаи, когда albedo уже убрал биндинг.
`1eca1d3` удаляет orphaned spot shadow view при
исчезновении extracted light и привязывает receipt
к существующей live phase. `d9ac447` завершает fog
движение у видимой кромки стены вне обоих световых
конусов. Три положительных spot отчёта и отрицательная
fog проверка сохранены. Нужно повторить motion и
fog на следующем release.
[Local spot audit](../../../artifacts/lighting/integration-base/release-9dbeb4a1ca30d6ea7caba163b45537b560763a61/local-spot-optical/audit).

### Состояние на паузе

Точный release `5c0e63e` собран. Все 16 нативных
захватов deformed skin прошли, включая четыре motion
проверки. Старое поколение атласа 2 исключалось
в кадре отзыва позы, затем применялось консервативное
поколение 3. Доказательство ограничено этим fixture.
[Нативное сравнение](../../../artifacts/lighting/integration-base/release-5c0e63e1a83c877276749dfe107221f2441a5952/deformed-skin-native/comparison.json).

На том же release четыре D32-сравнения ели и дуба
при авторском угле и 5° не прошли проверку смешанного
alpha-покрытия stock. Положительный вывод о замене
кастеров по этой серии делать нельзя.
[D32 отчёты](../../../artifacts/lighting/integration-base/release-5c0e63e1a83c877276749dfe107221f2441a5952/masked-d32/comparison.json).

Новый CPU-тест alpha admission на `5c0e63e` не
скомпилировался из-за сравнения вариантов enum.
В `be2a341` проверка исправлена, повтор ещё не запущен.
Fog withdrawal, Coastal receiver census и paged alpha
на `5c0e63e` остаются в очереди. В отдельных ветках
сохранены кандидаты `f4577f2` (resident alpha/LOD),
`05ff4ad` (границы terrain в отражениях) и `894ce64`
(фильтр теней в редакторе). Нативной приёмки этих
коммитов пока нет. Цель остаётся на паузе.
