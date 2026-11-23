# Проверка качества и стоимости

## Воспроизводимость

Для каждой серии сохранять commit SHA, dirty diff/hash, lockfile/build flags, executable hash, pack/loose mount order и content hashes, полный effective config, GPU/CPU/driver/API, render/output resolution, display/present mode, AA, exposure, солнце, wind phase, shader/OS-cache state. Native без Tracy используется для основного времени; отдельная Tracy/RenderDoc capture объясняет конкретный механизм. Снимок от другой ревизии не подтверждает текущую реализацию.

Проверки запускаются в чистом measurement slot, без конкурирующих GPU jobs. Замер окна в фокусе; accepted/excluded/dropped/invalid frames и причины сохраняются. Не удалять медленные кадры только потому, что они медленные. Cold startup, runtime warm-up, steady traversal, cuts и refresh cohorts помечаются отдельно.

Начальная схема сравнения: повторяемый A/A для dispersion; затем A/B/B/A на одной сборке с одним фактором в matched конфигурации. Для combined stack отдельно указывать состав и не приписывать общий выигрыш одному изменению. Сравнивать фиксированные виды и одинаково взвешенные пространственные bins с направлением движения. Turns/cuts не растворять в distance bins. Для надёжного p99 накопить достаточное количество независимых прогонов и кадров; желательно не менее 2 000 валидных тёплых кадров на основной режим, а малую выборку явно помечать.

Сохранять raw timings, frame/job/generation IDs, QPC anchors, reducer и точную его команду/версию. Определить quantile rule. Обычные интервалы PresentMon при синхронизации дисплея квантованы по refresh slots; они не являются ценой GPU прохода. Perf conclusions отделять от image correctness.

## Сценарии

| Сценарий | Что обязан доказать |
| --- | --- |
| Стоящая долина после загрузки | Maintenance и стабильный working set; нет полной неизменившейся пересборки; GPU costs включают всё освещение |
| Тот же spawn, взгляд в море | Workload действительно меняется; reflection/sky затраты не скрываются в другом submit; оба ракурса валидны |
| Полный существующий sweep туда/обратно | Bounded updates, shadow asset retention, distant coverage и отсутствие нарастающих очередей |
| Резкий поворот 180° / camera cut | Обоснованный history reset, ограниченная стоимость, полезное восстановление GI/reflections без stale результата |
| Солнце 5°, хребет → видимая долина | Offscreen/up-sun mountain shadow, согласованное освещение terrain, статики и тумана |
| Лес и тонкая листва | Alpha отверстия, стволы, двухсторонность, mip coverage, wind; без solid billboard подмены |
| Камень/ступень/ствол у земли | AO и contact отдельно/вместе/с GI; без black halos, peter-panning и повторного затемнения |
| Offscreen blocker входит/выходит из луча | Тень не зависит только от camera visibility; корректные invalidation и streaming demand |
| Движущийся skinned caster | Корректные depth/motion/RT updates для заявленных режимов; измеренная стоимость |
| Тонкая стена, проём, тёмное помещение | GI не пропускает свет через стену и не объявляет unknown освещённым небом; atlas внутри receiver действительно даёт ожидаемый вклад |
| Ocean/берег, объект вне основного кадра | Planar и cubemap отражают внеэкранные объекты, SSR fallback стабилен на краях и при повороте |
| Несколько плоскостей/локальных lights | Importance scheduling, разумное качество и возраст; bounded captures/updates без исчезновения теней |
| Fog в тени горы/леса и у локального света | Тени существуют внутри среды; поверхность и воздух не расходятся по visibility |
| Terrain brush/alpha material edit/undo | Изменяются shadow caster данные, RT scene, GI, reflections и fog где требуется; данные сохраняются через authoring |
| Два space с одинаковыми координатами, portal view | Нет чужой history/AS/cache; самостоятельный receiver demand; корректная общая atlas lifetime |
| Resize/смена preset/device-resource recreation | Без stale binds, утечки VRAM и блокирующей неограниченной пересборки |

Не нужно запускать одинаковые дорогие sweeps после каждого микропатча. Для локального изменения — проверки его риска; полный набор на интегрируемом milestone и в конце.

## Визуальные доказательства

Использовать фиксированные exposure, pose, wind phase, time of day и сопоставимую resident геометрию. Сохранять final color и нужные linear HDR/depth/normal/motion/visibility буферы. Сравнивать конкретные receiver regions с положительными и отрицательными контролями: полностью тёмная картинка сама по себе не доказывает правильную тень или GI.

Для преобразования, заявленного как точное (например binding-only), требовать совпадение depth/кастеров на фиксированном входе и отдельно функциональность при движении. Для приблизительных методов заранее зафиксировать допустимые boundary displacement, leakage, luminance/temporal error и perceptual проверки. Не требовать bit-identical изображение от нового AO/RT soft-shadow алгоритма; не разрешать оправдывать крупную потерю теней любым средним image metric.

AO выбирать на thin geometry, contact, terrain склонах, alpha crowns и движении. Сравнивать один уровень качества/стоимости, учитывать normal/depth processing и denoise. Проверять raw AO отдельно и его сочетание с GI; отдельный режим AO-off нужен для диагностики. Сравнение скриншотов с разными AO strength/exposure не является честным качественным сравнением.

Маленькая path-traced/offline сцена может быть эталоном для GI/soft shadows/AO; её perf не переносится на открытый мир. Проверка открытого мира остаётся обязательной по рабочему набору, streaming, coverage и стоимости подсистем.

## GI: цепочка полезного результата

Для выбранного visible receiver подтвердить последовательно:

1. Job завершён без ошибки; trace действительно исполнен на GPU.
2. Его geometry/material/light/space/view generation всё ещё актуальны.
3. Atlas/field опубликован и реально привязан к нужному shader/material.
4. Receiver расположен внутри валидного поля и получает ненулевой поддержанный вес нужных направлений.
5. Световой контроль даёт ожидаемую разницу в **linear HDR**, а отрицательный контроль её не даёт.
6. При движении/редактировании восстановление укладывается в declared latency и не читает ещё записываемый atlas.

`completed > 0`, `bound=true` и размер atlas по отдельности не заменяют шаги 4–6. Измерять также black-inside, lit-outside, unknown coverage и время до useful-lit-inside результата.

## Приёмка и результаты

Каждый stage получает: quality status, CPU/GPU cost со scope, RAM/VRAM peak, useful update latency, артефакт/команду воспроизведения, verdict. Общий ledger сравнивается с `BUDGETS_RU.md`. Проходы вне ledger — незавершённость измерения, а не нулевая стоимость.

В итоговой таблице отдельно стоят: интеграция корректной функции; состояние по умолчанию; достижение бюджета; ограничения устройств. Успешную узкую правку можно интегрировать до достижения бюджета всего lighting пакета. Не требовать общего FPS всей сцены для такого merge. Незавершённую визуально функцию нельзя объявить готовой из-за хорошего времени или множества unit tests.

Текущие tests/build logs из архивов — исторические свидетельства. В этой исследовательской поставке движок не собирался и не запускался; исполнитель goal должен сделать необходимые новые native проверки на своей машине.
