# Общая геометрия, LOD и идентичность размещения

Этап продвигает STREAM, IDENTITY, PACK и COOK из [приёмки](ACCEPTANCE.md).
Проверка проходит на авторском Portal Lab. Критерии полного мира и его
измерений сохраняются.

## Контракт World V4

- `WorldIndex` добавляет `base_objects: Vec<BaseObject>` и `meshes: Vec<MeshAsset>`.
  `Placement { id, pose, base: String, marker: Option<PlacementMarker> }`.
  `BaseObject { id, geometry: BaseGeometry, color, base_color_texture }`.
  `BaseGeometry` имеет tagged JSON `kind`: `Primitive { primitive: Primitive }`
  и `Mesh { mesh: String }`. `PlacementMarker::Inspectable` — типизированные
  данные для проверки независимости и будущего поведения. Записи placement
  по-прежнему адресуются парой `(space, id)`. Примитивы авторского уровня
  переходят в базовые объекты с теми же цветами и габаритами.
- `MeshAsset { id: String, key: String, bounds: Bounds, lods: Vec<MeshLod> }`,
  `MeshLod { vertices: u32, indices: u32, error: f32 }`. LOD 0 самый подробный.
  Границы в локальных метрах разрешают плоскую геометрию. Ошибка конечна,
  неотрицательна, задана в локальных метрах. Последовательность ошибок
  монотонна. Число индексов кратно трём и строго убывает между уровнями.
  Индекс запрещает дубликаты ID, пересечения payload paths и dangling
  references. Для placement проверяются повернутые границы базового объекта.
- `MeshVertex { position: [f32; 3], normal: [f32; 3], uv: [f32; 2] }`.
  `MeshGeometry { vertices: Vec<MeshVertex>, indices: Vec<u32> }`.
  Payload `.mesh` объединяет LOD от 0 до coarse, без padding. В каждом
  диапазоне сначала vertices (8 little-endian f32, 32 bytes/vertex), потом
  little-endian u32 indices. `MeshAsset::range(level: usize) -> Option<Range<u64>>`,
  `byte_len() -> Option<u64>`, `decode_lod(level, &[u8]) -> Result<MeshGeometry, WorldError>`.
  Суммы checked. Декодер проверяет точный размер, конечные позиции в bounds,
  корректные нормали и UV, индексы. Размер читаемого LOD ограничивается
  admission бюджета viewer. Схема может описывать большие assets и datasets.
- `mesh` в `mundus-cook` строит производный mesh payload и JSON `MeshAsset`
  из исходной Rust-декодируемой mesh geometry. Параметры исходника содержат
  ID, VFS key и LOD targets. Команда `mundus-cook mesh SOURCE.json NEW-DIR`
  публикует `mesh.json` и `payload/<VFS-key>` вместе. Использовать
  `meshopt` 0.6.2 на стороне cooker,
  сначала проверяя native API. Уплотнённые LOD сохраняют общий remap для
  позиции, нормалей и UV. Учитывать нормали и UV при упрощении, сохранять
  границы и швы. Если offline native preflight не проходит, зафиксировать
  причину и сообщить координатору. Runtime декодирует raw bytes без FFI.
  [Meshoptimizer](https://github.com/zeux/meshoptimizer) ·
  [Rust API 0.6.2](https://docs.rs/meshopt/0.6.2/meshopt/)
- Штатный world cook stage копирует exact-size mesh payload через тот же
  потоковой VFS-путь, что и текстуры. Производный индекс остаётся тем же
  источником диапазонов для loose и pack. Ключ scene cache учитывает базовые
  записи и геометрические границы, от которых зависит валидация сцены. При
  bump V3 явно отклоняется, derived данные пересобираются. Ветка сохраняет
  старый проверенный raw V3 pack как локальный отрицательный контроль.

## Публикация в viewer

- `WorldIndex` предоставляет lookup баз и геометрии с амортизированной
  оценкой O(1) через подготовленные таблицы viewer. Новый room job
  разрешает `base` при валидации сцены. Рендер использует `Mesh3d` и общий
  `Handle<Mesh>` конкретного LOD, общую пару mesh/material там, где совпадает
  состояние материала. Стабильная связь с `(space, placement, base)` живёт
  в записях и runtime metadata. Смена LOD обновляет визуальное представление.
  В проверочном срезе используются штатные Bevy render entities и batching.
  Компактный поток placements без ECS-объекта на каждый instance остаётся
  отдельной проверкой масштаба.
  [Bevy automatic instancing](https://bevy.org/examples/shaders/automatic-instancing/)
- Старт и приближение к порталу запрашивают coarse. Деталь вычисляется по
  projected bounds для основной и активной portal камер. На asset действует
  максимальный запрос. Начальная геометрия обязательна для readiness комнаты.
  Визуальный swap после подтверждения `RenderAssets<RenderMesh>`. До подтверждения
  остаётся прежний mesh. Потеря последнего demand освобождает ресурс после
  GPU подтверждения. Отменённое поколение не может опубликоваться. Входные
  чтения и ожидающие GPU bytes имеют явные лимиты и backpressure. Временная
  недоступность detail оставляет coarse.
- Материал, границы texture projections, тени и рабочий редактор используют
  ту же base запись. Остаётся отдельная проверка batched picking и плотного
  мира. Два одинаковых предмета в исходном срезе проверяют shared handle,
  уникальные placement IDs и смену LOD без смены выбора.

## Проверка

| Требование | Наиболее вероятный сбой | Проверка |
| --- | --- | --- |
| Диапазоны, атрибуты и LOD | Читается весь payload, UV или normals перетасованы | Размеры ranges и decoded геометрия, реальные loose/pack range bytes, corrupted range и недопустимые индексы |
| Scene и cache | Проверенная сцена переживает недействительную замену границ base | Негативный прогретый cook, no-change reuse и editor sparse change |
| Residency | Область опубликована до загрузки coarse, LOD теряет shared mesh при уходе камеры | Связанные GPU события, readback, прохождение в обе стороны, принудительный bounded run |
| Идентичность | ID меняется при смене handles, две копии с одной базой редактируются вместе | Два размещения, editor save/reopen, repack только затронутой сцены, выбор и pose сохраняются через LOD и reload |
| Сохранение прежнего поведения | При переходе на V4 ломаются water, grass, shadow view или texture streaming | Полные обычные packed, loose и edited маршруты и прежние валидаторы |

В исходном срезе оставить оригинальную геометрию без изменения layout.
Общий `sculpture` имеет два placements во дворе и одно в обсерватории.
`obelisk` используется только двором, чтобы наблюдать освобождение
последней ссылки при уходе и восстановление на обратном пути. Маршрут
ставит камеру близко и далеко от sculpture с фиксированным FOV.
