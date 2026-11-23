# Настройки, уровни качества и редактор

Это перечень требуемых возможностей, а не утверждение, что перечисленные поля уже существуют. Имена будущих ключей выбирает реализация. Используй текущий формат конфигурации/records, если он подходит; смена формата ради этого goal не требуется.

## Как устроить управление

Нужны именованные пресеты `Low`, `Balanced`, `High`, опциональный проверенный `RT Quality` и `Custom`. Названия не требуют одинакового алгоритма на любом устройстве. Сохраняй requested и effective настройки, причину fallback и фактические разрешения/samples/update rates. Если пользователь изменил поле пресета, показывай Custom и diff от исходного пресета; поддержи сброс отдельного поля и всего пресета.

Два разных владельца данных:

- Свет/мир/материал: направление и размер солнца, интенсивность, цвет, свойства среды, вода, alpha cutoff и two-sided, авторские shadow representations. Эти свойства определяют изображаемую сцену.
- Качество/производительность: разрешение, число семплов, дистанции детализации, частота обновлений, ограничения ресурсов и выбранный поддержанный алгоритм. Они определяют точность и стоимость представления.

Оба владельца используют records/VFS, сериализацию и editor UI. Это не повод создать два несовместимых способа задания одного и того же солнца. World/editor changes должны попадать в существующие invalidation/revision механизмы.

## Что обычно выводить

В простой панели показывай preset, основной метод, качество теней/AO/GI/reflections/fog, дальность теней и переключатели эффектов. Остальные параметры — в раскрываемой расширенной панели с единицами и объяснением влияния. Не требуется делать все низкоуровневые constants публичным API.

| Область | Доступные параметры | Зачем и что учитывать |
| --- | --- | --- |
| Основные тени | Метод Raster/Hybrid/RT для поддержанных режимов; дальность, число/границы каскадов, first split, overlap/fade; разрешения/atlas budget; filter quality | Большее покрытие на той же карте уменьшает плотность texels. Каскады должны иметь допустимые возрастающие границы |
| Геометрия дальних теней | Максимальная ошибка в texels/world units; shadow LOD/proxy policy; дальности детальной/упрощённой растительности и terrain; retention/hysteresis; рабочий набор | Управляет footprint и нагрузкой, не меняет число authored-объектов. Не привязывать UI к конкретным `valley-oak` ID |
| Мягкость солнца | Угловой размер источника; качество PCF/PCSS либо RT samples/denoiser | «Жёсткость» лучше представлять как размер источника и метод фильтрации. Размер солнца согласован с GI/reflections; произвольный blur не является физическим размером |
| Bias | Depth bias, normal offset, slope-dependent bias, где поддержано; безопасные диапазоны и единицы | Технические параметры для acne/peter-panning. Не скрывать утраченные мелкие тени огромным bias; фиксировать их в визуальных сравнениях |
| Shadow cache | Enable/policy, memory budget, guard/refresh policy, допустимая ошибка изменения солнца, max age для пригодных статических данных | Max age не разрешает держать неверную тень движущегося blocker. Динамика/изменения освещения могут немедленно инвалидировать cache |
| Локальные источники | Active shadowed-light budget, разрешения по importance, дальность/priority, обновления за кадр, fade/hysteresis | Лимит обслуживаемого runtime набора, а не число lights в данных мира. Point map обычно состоит из нескольких views |
| RT-тени | Rays/samples per pixel или tile, maximum trace distance, RT LOD/instance budget, alpha policy, denoise quality, history limits | Пропущенный дальний blocker не становится достоверно освещённой точкой. Нужны fallback/coverage и согласование с raster на границе |
| Contact shadows | Enable для вида/света, максимальная длина луча в метрах, шаги, thickness, distance/edge fade, допустимый contribution | Только короткая детализация конкретного света. Не задавать километровый screen-space ray ради дальних теней |
| AO | Выбранный поддержанный метод, Low/Medium/High/Custom, radius в метрах, object thickness, slices/steps или samples, falloff, intensity, max distance/fade, внутреннее разрешение, spatial/temporal quality | Radius и thickness особенно важны для thin geometry/haloing. Дополнительная intensity/power — осознанный художественный контроль, не компенсация неверного GI |
| GI | Enable/mode, размеры/каскады/spacing поля, лучи на probe, число обновляемых probes/jobs, GPU update budget, trace distance, hysteresis/age, visibility/bias/relocation settings при поддержке | Любая частота ограничена latency/coverage gate. Поля relocation или distance moments показываются только если такой алгоритм действительно реализован |
| GI ray scene | Геометрический/AS working-set budget, детализация и дальность, alpha fidelity, animation update policy | Отдельные raw buffer caps могут остаться в developer config; в UI нужны текущий working set, bottleneck и причина missing/unknown |
| SSR | Enable/quality, внутреннее разрешение, roughness cutoff/fade, depth thickness, traversal steps/distance, samples, temporal/denoise quality | При offscreen/miss переключать на валидный fallback. Roughness влияет и на выбор метода, и на фильтрацию |
| Planar | Enable/priority по поверхности, capture scale/resolution, max active planes, update rate/error/age, reflected-view distance/LOD, shadow policy, clipping tolerance | Обновлять одну совместимую плоскость для нескольких патчей. Стоимость вспомогательного view входит в бюджет; уменьшение resolution не гарантирует уменьшения draw cost |
| Cubemaps/probes | Разрешение, placement/influence volumes, priority, faces/updates per frame, refresh policy/max age, prefilter quality, parallax correction при наличии | Нельзя публиковать несовместимый набор граней разных поколений без явно проверенного blending. Небесная environment map и scene capture имеют разный смысл |
| Волюметрики | Enable/quality, internal resolution/froxel dimensions или ray steps, near/far integration range, local volume quality, shadowed-light budget, temporal/reprojection quality | UI должен соответствовать выбранной реализации: froxel dimensions не обязательны для ray-march пути. Дальность и samples должны давать предсказуемую стоимость |
| Среда и свет | Extinction/density, height falloff, scattering albedo, anisotropy, локальные volume bounds, sun color/intensity/angular size, exposure | Художественные/физические свойства данных. Качество не должно самовольно менять освещённость или цвет сцены |
| Общие пределы | Целевые времена подсистем, RAM/VRAM/in-flight caps, адаптивное качество on/off и его границы | Не называть budget полным, если он регулирует только один dispatch. Для воспроизводимых замеров adaptive policy отключена либо фиксирована и полностью записывается |

### Что уже есть в выбранной Bevy

В vendored `ScreenSpaceAmbientOcclusion` есть `quality_level`, `radius`, `constant_object_thickness`. В текущем коде quality presets задают `(slice_count, samples_per_slice_side)`: Low `(1,2)`, Medium `(2,2)`, High `(3,3)`, Ultra `(9,3)`; есть Custom. Это проверено по `vendor/bevy_pbr/src/ssao/mod.rs` на `ce24733`. Не выдавай остальные желаемые ручки за уже готовые поля API.

`ContactShadows` уже предоставляет `linear_steps`, `thickness`, `length`; компонент требует depth prepass. Подключение к камере, флаги конкретного света, качество данных depth и корректность в используемом material/terrain пути всё равно нужно проверить.

## Применение изменений

Каждое поле имеет тип, единицы, default, validation, capability requirement и способ применения. Типичные классы:

| Изменение | Ожидаемое действие |
| --- | --- |
| Exposure/цвет или отображаемая debug overlay | Изменить соответствующий uniform; history сбрасывать только там, где действительно нарушена его интерпретация |
| AO radius/thickness, contact длина, свет/окклюдер | Обновить параметры и инвалидировать затронутые temporal/history или shadow data |
| Resolution/число каскадов/размер поля/capture | Зарезервировать новые ресурсы, заменить согласованное поколение, безопасно освободить старое; не заблокировать frame-critical thread |
| Смена алгоритма/шейдерной permutation | Подготовить pipeline; показывать текущий effective режим до готовности нового; не выдавать компиляционный hitch за steady-state GPU cost |
| Правка terrain/material alpha/геометрии | Отметить соответствующие influence bounds/revisions; обновить raster shadows, AS/GI/reflection dependencies и редакторские previews |
| Camera cut/portal/world transition | Переоценить view demand и допустимость истории; не наследовать history из чужого space даже при одинаковых координатах |

Слайдеры не должны инициировать дорогой recook или полный rebuild мира на каждый ввод без coalescing/cancellation. Авторская правка сохраняется; производные задания могут объединяться по последнему поколению. Bounds и reserved bytes должны включать старые данные до завершения их GPU использования.

## Пресеты и диагностика

Balanced — проверенный профиль из `BUDGETS_RU.md`. Low снижает детализацию/обновления с документированными fallback; High повышает выбранные параметры; RT Quality доступен только при нужных capabilities и реальной реализации. Custom допускает намеренно дорогие настройки: интерфейс показывает ожидаемую нагрузку/превышение бюджета, а telemetry сохраняет effective значения.

Нужны debug views: каскады/texel density/caster LOD; shadow cache age/miss reason; direct visibility; AO отдельно; contact отдельно; GI coverage/unknown/age и его linear HDR вклад; SSR hit/miss и источник reflection; planar/probe age; volumetric light visibility; GPU/CPU ledger и память. Эти views нужны для проверки, но их стоимость не смешивается со shipping замером.

Приёмка настроек: editor → сохранить → перезапустить → тот же effective preset; переключить пресеты в движении; изменить radius/resolution/sun/terrain; сделать undo; повторить с pack + loose override. Нет stale generations, утечки памяти, зависания или скрытого изменения authored-света. Unsupported значения отвергаются с понятной диагностикой или отображаемым документированным fallback.
