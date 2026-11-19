# План окружения и проверки рендера

Работа продолжает VISUAL, STREAM и PORTAL из [приёмки](ACCEPTANCE.md).
Авторский Portal Lab проверяет общий путь. Критерии полного мира,
масштаба и производительности остаются исходными.

## World V3

Каждый `SpaceScene` содержит optional `sun: Option<Sun>`,
`water_surfaces: Vec<WaterSurface>` и `grass_patches: Vec<GrassPatch>`.
V2 явно отклоняется. Обновляются корни данных, fixtures и derived products.
Обычные индекс, sparse edits, cook и VFS сохраняют идентичность сцены.

- `Sun { direction: [f32; 3], color: [f32; 3], illuminance: f32,
  shadows: bool, shadow_distance: f32 }`. Direction — направление лучей
  в локальных координатах области. DirectionalLight и shadow maps живут
  в RenderLayers данной сцены и выгружаются с ней.
- `WaterSurface { id: String, vertices: Vec<[f32; 3]>,
  triangles: Vec<[u32; 3]>, color: [f32; 3], opacity: f32,
  flow: [f32; 2], wave_scale: f32 }`. Авторская конечная геометрия
  допускает разные высоты и уклоны по длине русла. Верхний winding,
  индексы, конечность значений и пространство проверяются. Рендер
  использует forward PBR, полупрозрачность и движущиеся нормали.
  `wave_scale` задаёт метры на повтор normal map, `flow` — метры в
  секунду по XZ.
- `GrassPatch { id: String, min: [f32; 2], max: [f32; 2], density: f32,
  seed: u64, blade_height: [f32; 2], blade_width: f32, color: [f32; 3],
  terrain_materials: Vec<u16> }`. Min/max в XZ. Пустой набор material IDs
  допускает все материалы. Density и seed задают воспроизводимое
  размещение. Механизм не зависит от ID авторской сцены.
- `Terrain::surface_at([f32; 2]) -> Option<TerrainSurface>`. Открытые
  поля `height: f32, material: u16`. Плоскость высоты совпадает с
  диагональю terrain mesh. ID берётся из ближайшей по весу вершины
  треугольника с устойчивым порядком при равенстве.

Проверка записей отделена от runtime admission. Трава строится на существующем
рабочем потоке с бюджетом кандидатов на резидентную область. Слишком
большая предполагаемая плотность снижает выборку. CPU не перебирает
отброшенные элементы. В renderer входят batched meshes, а не отдельные
entity на травинку. Перестройка после terrain edit использует новый
terrain snapshot. Нормали воды и материалы — обычные Bevy assets.

## Подключение viewer

Water, terrain, vegetation и солнце используют штатную готовность mesh,
material и directional light в соответствующем view. Portal RTT получает
источник света, относящийся к целевой области. Вода получает PBR-освещение
и пропускает часть фона, но сама не записывает непрозрачную карту теней.
При удалении комнаты освобождаются её геометрия и свет.

Проверены кандидаты из задачи. `bevy_water` 0.20 предлагает тайлы
океанской поверхности и отдельный путь глубины/отражений.
`bevy_grass` 0.20.6 даёт GPU LOD и собственную интеграцию теней
для одного отмеченного `GrassSun`. Для первого многовидового
среза сохранены authored meshes и изоляция солнца существующими
слоями. Точная замена этих механизмов требует опыта на большей площади.
[GEMI/bevy-grass](https://github.com/GEMI/bevy-grass) · [Neopallium/bevy_water](https://github.com/Neopallium/bevy_water)

Локальные
Bevy 0.20.1 API `StandardMaterial.uv_transform`,
`normal_map_texture`, `shadow_maps_enabled` и `NotShadowCaster`
закрывают минимальный путь.

## Приёмка этапа

1. CPU fixtures проверяют schema rejection, воду и её границы,
   согласование травы с треугольным terrain и повтор после правок.
2. Тот же packed/loose маршрут с тенями, texture lifecycle и
   terrain editor→cook→repack остаётся воспроизводимым. Фиксированная
   фаза воды на сравниваемых контрольных кадрах исключает разницу
   из-за разного I/O. Дополнительный контрольный кадр с другой
   фазой на той же позиции подтверждает движение нормалей.
3. Солнце и тени подтверждаются непустым render pass и парой кадров с той
   же позы. В сравнении отдельный кадр с выключенными тенями служит
   отрицательным контролем. Настройки обычного маршрута включают тени.
4. Ревью, реальные readbacks и GPU spans фиксируются на конкретном commit.
   Пороги полного мира не переносятся на короткий маршрут.
