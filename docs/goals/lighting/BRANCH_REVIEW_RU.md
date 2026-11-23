# Ветки: что интегрировать и что действительно ещё не готово

Снимок всех 32 GitHub refs на 23 ноября 2026 года относительно main `ce24733baeac026934d1059a3d538e6c616e4ed1`. PR в полученной коллекции нет. Удалять ветки и писать в remote в этом аудите не выполнялось.

## Не судить по одному ancestry

| Класс | Число refs | Результат |
| --- | ---: | --- |
| Совпадают с main | 2 | `main`, `goal/engine-foundation` |
| Патчи уже перенесены в main под другими SHA | 19 | 17 `work/*`, allocator и sun-horizon batch |
| Настоящие экспериментальные refs | 10 | Во многом общая стопка кода; не десять независимых подсистем |
| Отклонённый эксперимент | 1 | Parallel skin proof |

Git graph показывает 30 diverged refs. Но для 17 исторических `work/*` проверены 33 пары commit patches: stable patch IDs совпадают; для трёх бинарных файлов без patch text совпадают blob SHA. Поэтому считать все эти ветки «несмердженными работами» ошибочно.

Последние 16 коммитов main после общего `616924e` меняют только документацию `STATE.md` и `BOUNDED_GI_AND_REFLECTIONS.md`. Текст main содержит отчёты о более свежем экспериментальном коде, которого в самом main ещё нет. Перед запуском нового goal нужно установить согласованную кодовую базу.

## Решения по codex refs

| Ветка / tip | Что делать сейчас | Что нужно для default/production |
| --- | --- | --- |
| `c3-paired-pipeline-at-draw` / `1a8ffc6` | Интегрировать проверенный узкий opt-in набор вместе с необходимой reviewed базой | На одной сборке: original indices + stock binding; paired + stock; paired + late binding. Движение, LOD/fallback и другие views; бюджет теней |
| `rtgi-combined-optimizations` / `f425b6e` | Консолидировать полезные reviewed renderer/lifetime части | Отдельно доказать useful GI у видимого получателя, а не принять все флаги по суммарному timing |
| `irradiance-owner-snapshot` / `c190048` | Интегрировать targeted owner-correctness fix с базой | Native false same-owner ChangedOwner ушли; это не закрывает GI lighting quality |
| `combined-pregraph-candidates` / `6d1dabc` | Сохранить контролируемый opt-in; можно интегрировать качественно проверенную инфраструктуру | Повторные matched CPU measurements и отсутствие image/lifetime регрессии; общего ускорения показа пока не доказано |
| `reuse-changed-visible` / `c45844c` | Консолидировать с combined-pregraph | Не переносить одну и ту же правку повторно |
| `identical-previous-mesh-transform` / `62a0ad3` | Консолидировать с combined-pregraph | Те же условия; факт пропуска writes не равен выигрышу whole pregraph |
| `receiver-first-irradiance` / `d975eb0` | Полезные ordering/diagnostics можно интегрировать | Нельзя публиковать atlas, который ещё записывается; нужны согласованная частичная публикация и полезный HDR результат |
| `retained-receiver-linear-hdr` / `5fe6126` | Интегрировать reviewed lifetime/diagnostic slices с учётом уже эквивалентных частей combined | Native linear-HDR и задержка current-generation результата остаются открытыми |
| `water-planar-comparison` / `fbede27` | Использовать как базу сравнения и доработать | 18 native image pairs, корректные current capture/fallback и reflection GPU cost; не только CPU/shader tests |
| `deferred-paired-oak-fixture` / `5b0672c` | Оставить экспериментом до проверки | По последнему отчёту Rust compilation и native color/depth/normal/motion parity ещё не доказаны |
| `sun-horizon-batch` / `e05b526` | Уже в main как `ae5e81f` | Повторный merge не нужен |
| `viewer-global-allocator` / `ed6ea4d` | Уже в main как `89a6dfd`, optional feature | Оснований делать mimalloc default для текущего workload нет: presentation quantiles те же, private memory примерно +438–442 MiB |

Рекомендация «интегрировать opt-in» означает полноценный review/локальную интеграцию корректной функции, а не автоматическое включение всех экспериментальных флагов. Она также не означает, что этот аудит уже провёл новые native tests.

## C3: снимается старое возражение, остаётся конечная проверка

Промежуточный `f8db167` нарушал доступность зарегистрированного `DrawPrepass<DrawShadowMesh>`. Последний `1a8ffc6` сохраняет регистрацию и readiness. Поэтому старое возражение нельзя использовать как причину дальнейшей задержки именно последнего варианта.

Фиксированный A/B доказал одинаковые 4 194 304 D32 слова и draws при снижении bindings. Однако paired геометрия включена в обеих arms; новый late binding ещё нужно сопоставить с исходной геометрией на той же сборке. Это узкая проверка, которую можно закончить. Общий FPS всей тяжёлой сцены не должен быть условием интеграции этой правки.

C3 tip содержит 33 commits ahead и меняет 67 файлов относительно общей main базы: в нём уже есть RTGI-combined, camera profiles/reset, proof tooling и другие изменения. Combined-pregraph при этом в него не входит. Слепой merge по одному названию ветки — плохой способ выбрать базу. Сначала определить зависимости, затем консолидировать reviewed stack и не потерять более свежую документацию.

## Исторические work refs

Уже перенесены патчами: `coastal-highlands-assets`, `coastal-highlands-continental`, `exterior-stress-corpus`, `grass-patch-index`, `pack`, `portal-endpoints-records`, `terrain-cook`, `terrain-coverage`, `terrain-coverage-review`, `terrain-overview-cook`, `terrain-pages`, `terrain-proof`, `terrain-runtime`, `texture-data`, `view-index`, `viewer`, `world`.

`work/streamed-skin-native-proof-224adc8` отклонён обоснованно: repeated A/B/B/A дал App p95 9,348→13,190 и 9,696→13,049 мс, также ухудшились Game tails. Медианы улучшались, но это не оправдывало принятие. Этот эксперимент не является обязательным предварительным шагом для текущего lighting goal.

## Доказательства и статус

Полные 32 refs и ancestry: `evidence/branches/branch_inventory.json`. Stable patch equivalence: `evidence/branches/equivalence-results.json`; исходные сравнения и отдельные доказательства allocator/horizon сохранены рядом. Подробности и pinned source links: `appendices/BRANCH_SOURCE_AUDIT_EN.md`.

Основания текущих решений: [C3](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11165-L11218), [combined/owner](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L10503-L10630), [CPU matrix](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L11062-L11132), [water pending](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L9931-L9942), [skin rejection](https://github.com/Newrite/MundusEngine/blob/ce24733baeac026934d1059a3d538e6c616e4ed1/docs/goals/tamriel/STATE.md#L5083-L5121).
