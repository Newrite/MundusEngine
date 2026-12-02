# Показательные цепочки

FormID приведены в контексте исходного `Starfield.esm`, кроме явно названного DLC. `REFR` — запись размещения. Подпись стрелки указывает поле записи, членство в группе или переход в файловые ресурсы. Соответствие записей подтверждено на локальных копиях, если рядом не указана иная граница доказательства. [Воспроизведение](evidence.md).

## PackIn и определения

`DesktopPC_Sitting01_TechChair_Packin` показан вместе с внешним размещением. У `LC107LegacyShip_CredtankShelf01_Active` показаны внутренние авторские связи. Для LC107 стрелки начинаются с базы и ячейки шаблона.

```mermaid
flowchart TD
  A["REFR 0011F14D · Galbank Archives"] -->|NAME| B["PKIN 003B8F7C · DesktopPC + TechChair"]
  B -->|CNAM| C["CELL 003B882E · storage"]
  C -->|child group| P["REFR 003B8F7D · pivot"]
  C -->|child group| D["REFR 003B8F7F · computer"]
  C -->|child group| H["REFR 003B8F7E · chair"]
  D -->|NAME| E["FURN 003B4C96 · DesktopPC_Sitting01_NPCOnly"]
  H -->|NAME| I["FURN 0002F423 · NPCChairTech03_Free"]
  F["PKIN 002E82AE · LC107 shelf"] -->|CNAM| G["CELL 0008D024 · storage"]
  G -->|child group| J["REFR 002E83A7 · pivot"]
  J -->|NAME| M["STAT 0003F808 · PrefabPackinPivotDummy"]
  J -->|XLKR and keyword 0009FD80| K["REFR 002E838E · responsive light"]
  J -->|XLKR and keyword 0009FD7F| L["REFR 003A2F57 · trigger"]
  J -->|XLKR and keyword 002E47A3| N["REFR 002E83A2 · enable marker"]
  J -->|VMAD| S["LC107CredTankShelfRefScript.pex"]
  P -->|NAME| M
```

LC107 имеет 12 авторских `REFR` в storage cell. Скриптовый исходник из `ContentResources.zip` обращается к членам по именованным keywords. BA2 подтверждает отдельный скомпилированный `scripts/lc107credtankshelfrefscript.pex`. `STAT PrefabPackinPivotDummy` переиспользуется двумя PackIn, а обе pivot-записи сохраняют собственный ID и роль. CK описывает перенос свойств и перенаправление алиасов на развёрнутый pivot. В этой диаграмме показаны статические данные плагина. [PackIns](https://starfield.creationkit.bethesda.net/PackIns).

`GBFM LC175Re939StarStation [000013B6]` → `ANAM` → `GBFT Spaceship [0000346E]`. `STRV` шаблона называет `BGSAnimationGraph_Component`, а экземпляр GBFM хранит блок этого типа с `ANAM` `AnimTextData\Tables\Graphs\ShipRoot.agx` и `BNAM` `ships\discovery\characterassets\skeleton.rig`. Обе зависимости найдены в `Starfield - Animations.ba2` под `meshes/`. У `GBFT` нет этих конкретных путей. [xEdit Animation Graph](https://github.com/TES5Edit/TES5Edit/blob/6eec3af07539c5d1862da575bf5c1b55cf469827/Core/wbDefinitionsSF1.pas#L6104-L6112), [runtime component](https://github.com/libxse/commonlibsf/blob/d7a15706e86ec4c1f9423a5a33bc352d9f58c08e/include/RE/B/BGSAnimationGraphComponent.h).

## Записи окружения и ресурсы

```mermaid
flowchart LR
  B["BIOM 001160EF · ForestConiferousLife32"] -->|ENAM| C["CLMT 0013EC2B · ClimateForestConiferous01"]
  C -->|WSLT · 20| W["WTHS 00040601 · WeatherPartlyCloudyList"]
  W -->|RFDP| P["WTHS 000E838C · WeatherPartlyCloudyTemplate"]
  W -.->|RDIF · разобранный фрагмент| F["CLDF 000B7903 · CloudsPartlyCloudy03"]
  F -->|REFL · path| D["cloud_shadows_partlycloudy_02b_opacity.dds"]
  B -->|INAM| A["WATR 00104792 · WaterAlgae"]
  B -->|JNAM| U["WaterCalmMossClumpy.mat"]
  L["REFR 0022A8F9 · VecteraMine01"] -->|NAME| G["LIGH 000472D4 · spot"]
  G -->|NAM0 · gobo path| T["lgt_gobo_slatsthintileableaberrated_color.dds"]
  Q["REFR 0020976D · fountain"] -->|NAME| E["ACTI 0003084F · Water16m1mDepthFountain"]
  E -->|WTFM| R["WATR 00062BE5 · WaterClearSterile"]
  R -->|ENAM · absorption| S["CUR3 002C3BC5 · Water_Absorption_River_New"]
  E -->|WMAT| M["WaterSmooth.mat"]
  M -->|Import| N["WaterCalm.mat and Water1Layer.mat"]
  M -->|texture path| H["WavesSoft_normal.dds"]
```

| Группа | Цепочка и граница |
| --- | --- |
| **Визуальные материалы** | `STAT Caution_Cone01Static [003979B7]` → `MODL` → `meshes/setdressing/caution/caution_cone01static.nif` → `BSLightingShaderProperty` с путём `Materials/SetDressing/CautionConeAndTape/CautionConeAndTape_Plastic.mat`. У того же NIF есть отдельные материалы декали, резины и деталей. Авторский JSON `.mat` в CK zip импортирует `1LayerStandard.mat` и `Common/Plastic/PlasticDirty03.mat`. У последнего есть, например, путь `textures/common/plastic/plasticdirty01_color.dds`. `BIOM ForestConiferousLife32` → `NAM1` → `LMSW DecalDirtPacked04_Brown [000BF07A]` содержит пару `Decals/Ground/Dirt/DecalDirtPacked04.mat` → `Decals/Ground/Dirt/DecalDirtPacked04_Brown.mat` в `REFL`. CK поддерживает swaps также у ссылки и на уровне PackIn. Это два наблюдаемых способа переиспользовать визуальный ресурс. [Material Swaps](https://starfield.creationkit.bethesda.net/Material_Swaps), [Material Inheritance](https://starfield.creationkit.bethesda.net/Materials_and_Textures/Material_Inheritance), [LMSW runtime](https://github.com/libxse/commonlibsf/blob/d7a15706e86ec4c1f9423a5a33bc352d9f58c08e/include/RE/B/BGSLayeredMaterialSwap.h) |
| **Shader definitions** | Цепочка конуса доходит до авторского `Materials/Layered/ShaderModels/1LayerStandard.mat` с объектами и параметрами модели. CK поддерживает создание shader model и наследование от неё. Просмотрщик NifSkope загружает `.mat`/`.cdb` через `CE2MaterialDB`. В установленном `Materials.ba2` находится `materials/materialsbeta.cdb`, а в `Shaders.ba2` — `shadersfx/shaderspc_dx12_105.fxp`. Эти ресурсы задают границы авторского описания, базы runtime-материалов и пакета шейдеров. Конкретный индекс DX12 bytecode для материала конуса не прослеживался. `EFSH` — отдельная форма эффекта, её назначение следует отличать от `ShaderModels/*.mat`. [Material Editor](https://starfield.creationkit.bethesda.net/Material_Editor), [библиотека CK](https://starfield.creationkit.bethesda.net/Material_Library_File_View), [NifSkope loader](https://github.com/fo76utils/nifskope/blob/3797c8939058f34b9b3a2fea6e2259f0e4fbfa48/src/gamemanager.cpp) |
| **Collision и физические параметры** | Тот же `STAT Caution_Cone01Static` → `.nif` → `bhkNPCollisionObject`/`bhkPhysicsSystem` → встроенный Havok `TAG0` с `hknpPhysicsSystemData`. `COLL L_CLUTTER_NOCUT [00065A3A]` имеет index `55` и в `CNAM` ссылается среди прочих на `COLL L_STATIC [00088762]`. `MATT MaterialPHYPlasticCautionCone [000091D8]` отдельно имеет `PNAM` на `MATT Material_Plastic [0002295E]` и `HNAM` на `IPDS PHYPlasticCautionConeImpactSet [000091D6]`. Одна строка `IPDS.PNAM` связывает `MATT Material__GenericMaster [000223D2]` с `IPCT PHYPlasticCautionConeImpact [000091DA]`. Числовые индексы/материал конкретного тела из TAG0 в этой пробе не декодировались. CK документирует ещё одну связь между ними. Для `ComIntRmSmMidBot01` смена плитки на ковёр может сохранить исходный контактный материал. Поле `CollisionSettings → Material Type Override` связывает новый `.mat` с подходящим `MATT`. [Overriding Material Types](https://starfield.creationkit.bethesda.net/Overriding_Material_Types), [Collision Layer](https://starfield.creationkit.bethesda.net/Collision_Layer), [MATT runtime](https://github.com/libxse/commonlibsf/blob/d7a15706e86ec4c1f9423a5a33bc352d9f58c08e/include/RE/B/BGSMaterialType.h), [NIF типы](https://github.com/ousnius/nifly/blob/47993ec6540a09453f6d53fded6c1eec91dcf3eb/include/bhk.hpp#L396-L444) |
| **Анимация** | `IDLE MQ101_039c_ArtifactsTogether03_00AF6F09_Walter_Reaction [0000099C]` → `DNAM` `AnimTextData/Tables/Graphs/Human_Root.agx`, `ENAM` `DynamicIdle` и `GNAM` `actors/human/animations/scenes/mq101_039c_artifactstogether03/reactions/npcmwalterstroud/rxt_00af6f09.af`. Граф и клип есть в `Animations.ba2` под `meshes/`. Idle Noel `[0013EADB]` использует тот же граф и событие, с собственным клипом. В цепочке корабля выше отдельно присутствует `.rig`. Правила выбора idle, граф, событие, риг и клип образуют разные интерфейсы. [TESIdleForm](https://github.com/libxse/commonlibsf/blob/d7a15706e86ec4c1f9423a5a33bc352d9f58c08e/include/RE/T/TESIdleForm.h), [Package](https://starfield.creationkit.bethesda.net/Package) |
| **Погода** | `BIOM.ENAM` задаёт `CLMT`. `WSLT` у климата леса включает `WeatherPartlyCloudyList` с весом `20`. `RFDP` задаёт наследуемую форму погоды, а `RDIF` включает значение `000B7903` в поле, сопоставленном с `pClouds` для этого образца. В `REFL CloudsPartlyCloudy03` найден путь к cloud-shadow DDS, совпадающий с именем в `Textures10.ba2`. CK отдельно документирует переназначение климата биомов атмосферой планеты. Маршрут из туториала через `ClimateSandstorm` — пример редактирования, локальный граф выше отражает сохранённые значения. [Weather](https://starfield.creationkit.bethesda.net/Weather), [Atmosphere](https://starfield.creationkit.bethesda.net/Atmosphere), [Creating a Weather System](https://starfield.creationkit.bethesda.net/Creating_a_Weather_System) |
| **Освещение** | `REFR 0022A8F9` → `LIGH LGT_Interior_Spot_NS_Gobo_Grid_Cool_002_8k [000472D4]` → `NAM0` → gobo `.dds` из `Textures05.ba2`. Ячейка `VecteraMine01 [0001054C]` через `LTMP` берёт отдельный `LGTM KreetBase01LGTtemplate [0006BCF8]` для ambient, fog и дальностей. Второй пример `LIGH LGT_Helmet_Flashlight [0001ED2D]` → `LNAM` → `LENS HelmetLightFlare [0024E7DA]` → `FNAM` → `textures/effects/lensflares/lenssoftreflectionround02_color.dds`. Для внешне управляемых огней CK описывает `TODD` с приоритетом Reference → Cell → Biome → Star. Прямые linked refs дают источнику управление эмиссией нескольких мешей. Это отдельное правило от `LTMP`. [Lighting Template](https://starfield.creationkit.bethesda.net/Lighting_Template), [Time of Day](https://starfield.creationkit.bethesda.net/Time_of_Day), [Linked Lighting](https://starfield.creationkit.bethesda.net/Linked_Lighting) |
| **Вода** | `REFR 0020976D` → `ACTI Water16m1mDepthFountain [0003084F]`. `WTFM` → `WATR WaterClearSterile [00062BE5]` → `ENAM` → `CUR3 Water_Absorption_River_New [002C3BC5]`. Та же кривая есть у `WaterClear` и `WaterSulfuric`. У ACTI отдельно `WMAT` → `WaterSmooth.mat` → imports `WaterCalm.mat`/`Water1Layer.mat` и `textures/water/wavessoft_normal.dds` из `Textures10.ba2`. Сам `MODL` указывает на `Water16m1mDepth.nif`, где обнаружен `WaterPlaceholder.mat`. У `BIOM` тоже раздельные `INAM` и `JNAM`. Точный приоритет, если все возможные источники воды настроены одновременно, здесь не проверен. [Water Systems](https://starfield.creationkit.bethesda.net/Water_Systems), [Biome Form](https://starfield.creationkit.bethesda.net/Biome_Form), [World Spaces](https://starfield.creationkit.bethesda.net/World_Spaces) |
| **Condition Forms** | `SCEN CREW_EliteCrew_GideonAker_RecruitScene [00014F43]`, `SCEN …SophiaGrace_Recruit [00147952]` и другие сцены → `CTDA` с функцией `837 IsTrueForConditionForm` → `CNDF CREW_CND_DIAL_Greeting_Recruit [0027DF9E]` → три собственных `CTDA`. Движок исполняет условия с субъектом и целью вызова. CK описывает контекст квеста/пакета и группировку последовательных OR. Эта ветка данных не требует `.pex`. Отдельная скриптовая ветка вызывает `ConditionForm.IsTrue` через native API с bool-результатом, в поставке есть `ConditionForm.psc` и `scripts/conditionform.pex`. Точная сигнатура сверена по поставляемому `.psc`, поскольку страницы CK расходятся по возвращаемому типу. [Conditions](https://starfield.creationkit.bethesda.net/Conditions), [пример Crew](https://starfield.creationkit.bethesda.net/Creating_Crew_and_Companions), [xEdit функции](https://github.com/TES5Edit/TES5Edit/blob/6eec3af07539c5d1862da575bf5c1b55cf469827/Core/wbDefinitionsSF1.pas#L657-L666) |