# Исследование основы Mundus Engine

В корне проекта проверены SHA-256 всех восьми оригиналов из
[manifest](materials-manifest.json). Номера страниц относятся к PDF-файлам.

| Источник | Прочитанные разделы и применение |
| --- | --- |
| Horizon Zero Dawn | С. 8–20, 29–42, 45–56, 97–104. Cooker отделяет payload от зависимостей и даёт отдельный индекс. Общие ресурсы удерживаются по логическому ID. I/O, активация и приоритеты кадровой работы измеряются отдельно. Размеры блоков на PS4 проверяем под Windows-корпус. |
| Sunset Overdrive | С. 56–76, 101–123, 127–133, 150–175. ID размещения сохраняется при перегруппировке зон. Грубое покрытие, texture mips и телепорт имеют разные потребности. Доклад измерял тяжёлые фиксы при активации и скачки при выгрузке. Ограничиваем обе очереди. |
| Ghost of Tsushima | С. 41–49, 55–61, 72–76, 91–93, 101–109. Terrain и размещения преобразуются заранее. Индекс отдельно адресует mip и mesh LOD. Швы высот и правила травы исправляются на стадии cook. Числа PS4 относятся к исходному проекту. |
| Scaling Tools for Millions of Assets | С. 14–32, 36–52, 59–69, 75–85. Общая проекция метаданных связывает редактор, преобразование и runtime. Кэш учитывает зависимости и версии. Индекс уменьшает повторное открытие мелких файлов. Результаты mmap получены на специальном формате и инфраструктуре студии. |
| Geometry clipmaps | С. 2, 6, 13–14. Соседние уровни сходятся на общих вершинах, обновляются только сдвинутые полосы. В Mundus сначала проверяем общие samples и объём затронутого GPU upload. Реализация использовала DX9. |
| GPU instancing | Строки 30–83, 127–185 TXT. Плотные runtime draw keys отделены от устойчивых IDs для selection. Компактизация не сохраняет порядок. DX12/SM6.6 из материала задаёт условия для его реализации. |
| The Visibility Buffer | С. 4–7, 11. Triangle и instance keys позволяют восстанавливать material lookup. Сравниваем измеренные проходы на обычном Bevy до решения о своём backend. Кривые стоимости зависят от аппаратуры и сцены. |
| Filtered and Culled Visibility Buffer | С. 46–50, 56. Несколько видов разделяют чтение геометрии с отдельным culling. Portal view разделяет residency и измеряется отдельно по CPU, GPU и памяти. Анализ относится к конкретному рендереру 2016 года. |

## Проверенные локальные revisions

Пустая ячейка обозначает отсутствие найденного файла лицензии или публичного
`origin` при инвентаризации корня. Снимки используются как референсы.

| Каталог | Публичный origin | HEAD | Файлы лицензии в корне |
| --- | --- | --- | --- |
| AnvilLOD | [CageTV/AnvilLOD](https://github.com/CageTV/AnvilLOD) | `e10cb46219727d819a298b2c4a0c23e6f6228d20` | LICENSE.txt |
| BodySlide-and-Outfit-Studio | [ousnius/BodySlide-and-Outfit-Studio](https://github.com/ousnius/BodySlide-and-Outfit-Studio) | `b32b6b31d21d16f62bdd7517d15847c046389a1a` | LICENSE |
| ByroRedux | [matiaszanolli/ByroRedux](https://github.com/matiaszanolli/ByroRedux) | `f1b3c39b69bda43e8d49c1aef8f40a57ba7508f2` | LICENSE |
| flaxengine | [FlaxEngine/FlaxEngine](https://github.com/FlaxEngine/FlaxEngine) | `533d9332f34a98f1e858203cfca390ac94538c45` | LICENSE.md |
| mudcrab | [Mudcrab-Team/mudcrab](https://github.com/Mudcrab-Team/mudcrab) | `56ddb5f4d2489ac7634945dcb0dfe9aa791ccccd` | LICENSE |
| Mutagen | [Mutagen-Modding/Mutagen](https://github.com/Mutagen-Modding/Mutagen) | `b55de3715229bca562f99baa3dcae5c001f812d7` | LICENSE.txt |
| nifly | [ousnius/nifly](https://github.com/ousnius/nifly) | `c75e67627c6629e2362c787d39670092bc2fda95` | LICENSE |
| nifskope | [fo76utils/nifskope](https://github.com/fo76utils/nifskope) | `380631a408c54f82bfbd70786c75e8bfa4945ecb` | LICENSE.md |
| PGPatcher | [hakasapl/PGPatcher](https://github.com/hakasapl/PGPatcher) | `f690f2fcb5a1588363ebdeb18fcea5d487507f68` | LICENSE |
| serde-hkx | [SARDONYX-sard/serde-hkx](https://github.com/SARDONYX-sard/serde-hkx) | `3f53c0596dd916c964d7efe71fb514cc74430a51` | LICENSE-APACHE, LICENSE-MIT |
| serde-hkx-enhanced | [SARDONYX-sard/serde-hkx-enhanced](https://github.com/SARDONYX-sard/serde-hkx-enhanced) | `8246ce8c693781fb99eab0db94cc630bc107b17d` | LICENSE |
| Skyrim VFX Editor Rust | | `4030290ccf83e4bab2af0e9798bf45d67cf67cd8` | |
| Skyrim-Animation-Studio | [CultCCC/Skyrim-Animation-Studio](https://github.com/CultCCC/Skyrim-Animation-Studio) | `0a6973342b37006dc06bd626a148c38133ced18b` | LICENSE |
| skyrim-community-shaders | [community-shaders/skyrim-community-shaders](https://github.com/community-shaders/skyrim-community-shaders) | `95e1f69d33a1ccc8ea1464039b456e0593183f21` | |
| SR-Exterior-Cities-Patcher | [TheOneAndOnlyJ3w3ls/SR-Exterior-Cities-Patcher](https://github.com/TheOneAndOnlyJ3w3ls/SR-Exterior-Cities-Patcher) | `dc919d97e17dd741a994c25e8e58bcdd71448612` | LICENSE.md, LICENSE.txt |
| TES5Edit | [TES5Edit/TES5Edit](https://github.com/TES5Edit/TES5Edit) | `d1960eaf5699da3bdd56447a561daac9511efbb1` | LICENSE.txt |
| TreeLODGen | [Cl3mus33/TreeLODGen](https://github.com/Cl3mus33/TreeLODGen) | `4b29e3fac572126c9a9e4b2d1316422fdb59029d` | LICENSE |

- **Flax Engine.** `Source/Engine/Content/Asset.cpp`, `Asset::onLoad` и
  `onLoaded_MainThread`, отделяет готовность от публикации. В
  `Graphics/Textures/StreamingTexture.cpp`, `CreateStreamingTask`,
  `OnSync` и `UpdateAllocation`, различаются данные mip, allocation и
  резидентность. В ветке `CreateStreamingTask` для прямого понижения до
  ненулевого уровня остался TODO. `Content/Storage/FlaxStorage.cpp`,
  `LoadAssetChunk`, читает диапазоны, а `FlaxChunk.h` хранит 32-битные
  смещения. `Content/Assets/ModelBase.cpp` выделяет отдельные запросы LOD,
  `SkinnedModel.cpp` разделяет skeletal metadata и начало streaming.
  Локальная LICENSE.md описывает Flax Engine EULA.
- **Инстансинг анимированных моделей Flax 1.13.** В закреплённом
  `Source/Engine/Level/Actors/AnimatedModel.cpp` класс
  `AnimatedModelRenderListExtension` размещает позы в общем
  GPU-буфере. `SkinnedMesh::Draw` передаёт текущее смещение и
  знаковый сдвиг предыдущей позы. `RenderList::SortDrawCalls`
  объединяет совместимые записи после сортировки. При отрисовке
  `DrawsEqual` также сверяет фактическую геометрию. Состояние
  skinning, включая предыдущую позу, остаётся частью совместимости.
  `PostDraw` пишет изменённые диапазоны или весь занятый префикс,
  когда отдельных обновлений много. Размеры и пороги относятся к
  Flax. В Bevy 0.20.1 `SkinUniforms` уже хранит два GPU-буфера
  и per-instance index в storage варианте. Сравниваем реальные
  группы draw, изменённые байты и число записей upload, время
  поз, main/shadow и storage versus uniform fallback. Flax сообщает
  5 000 простых моделей на RTX 2080 Ti для своей сцены и пресета.
  [Flax Facts #34](https://flaxengine.com/blog/flax-facts-34/)
- **Физические mip allocations.** При `UpdateAllocation` Flax создаёт
  ресурс с уменьшенными размерами и меньшим числом уровней. GPU-задача
  копирует общие уровни, затем `OnSync` публикует замену. В Mundus
  собственный диапазон tail читается из VFS целиком для каждой смены tier.
  В Bevy 0.20.1 `GpuImage::prepare_asset` в
  `bevy_render/src/texture/gpu_image.rs` передаёт descriptor и порядок
  уровней в `create_texture_with_data`. За этими границами учитываем
  промежуточные объёмы чтения и сосуществующие изображения.
- **Стыки terrain LOD.** В локальном Flax `TerrainChunk::Draw` передаёт
  уровни соседних чанков, а `TerrainPatch.cpp` выравнивает семплы по
  общему краю mip-уровней. Связь уровней пригодна как контроль для
  следующего дальнего покрытия Mundus. Это рендер текстурного heightmap
  со своим morphing, тогда как текущий V5 использует готовые mesh pages
  с точным периметром.
- **Overrides.** Mutagen
  `Mutagen.Bethesda.Core/Extensions/OverrideMixIns.cs`,
  `WinningOverrides<TMajor>`, отмечает обработанный FormKey до фильтрации
  deleted record. В TES5Edit `Core/wbDefinitionsCommon.pas` обращается к
  `WinningOverride`. Для будущих адаптеров это повод отличать удаление
  выигравшей записи от отсутствия записи в слое.
- **Mesh metadata.** nifly `include/NifFile.hpp`,
  `GetShapeBoneWeights`, даёт отдельный доступ к весам, а NifSkope
  `src/gl/bsshape.cpp` связывает отображение со skin partition.
  BodySlide `src/files/TriFile.h` различает body и head TRI, а также
  position и UV morphs. Обычная обработка статических вершин не охватывает
  эти данные.

## Проверка стека и измерительной машины

- Bevy 0.20.1 требует Rust 1.97.1 или новее. Локально есть Rust 1.99.1.
  `bevy_egui` 0.43.1 использует зависимости Bevy `^0.20.0`.
- В cached `bevy_camera` 0.20.1 `PerspectiveProjection` поддерживает
  reverse-Z oblique plane. Для нормали `(0, 0, -1)` код использует `near`
  без поправки плоскости. Основной view проверяется при приближении ближе
  обычного near. [Исходник Bevy](https://github.com/bevyengine/bevy/blob/v0.20.1/crates/bevy_camera/src/projection.rs)
- При проверке 19 ноября 2026 обнаружены AMD Ryzen 7 5800X3D, 32 GiB RAM и
  NVIDIA GeForce RTX 4070, 12 282 MiB, драйвер 621.14. Это инвентаризация.
  Пресет, частота кадров, память процесса и GPU-проходы требуют замера
  на готовой сборке.
