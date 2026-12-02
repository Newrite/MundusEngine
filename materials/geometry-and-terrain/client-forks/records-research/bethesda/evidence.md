# Происхождение данных и воспроизведение

## Установки и профили

Срез от 3 декабря 2026 года. Версии извлечены из метаданных исполняемых файлов. `ModOrganizer.ini` указывает имя профиля и `gamePath`. Числа активных отметок получены из файлов выбранных профилей.

| Источник | Наблюдение |
| --- | --- |
| `F:\SteamLibrary\steamapps\common\Starfield` | `Starfield.exe` и `CreationKit.exe` `1.16.244.0`. Steam build IDs `23518663` и `23516818` соответственно. `sfse_1_16_244.dll` `0.0.2.21`. |
| `F:\Modding\MO2 Starfield` | `ModOrganizer.exe` `2.5.3beta11`, INI `2.5.3`. Настроен указанный выше Starfield, выбран профиль `Default`. `plugins.txt` содержит `204` отмеченные позиции и `0` неотмеченных. В `modlist.txt` `269` строк `+`, `25` строк `-`, `8` управляемых записей `*`. Это показатели исходных файлов, число всех модулей после неявной загрузки и VFS-резолвинга не выводилось. |
| `F:\MO2 - Skyrim - VanillaLike` | MO2 `2.5.2`. INI задаёт `gameName=Skyrim Special Edition`, `selected_profile=Vanilla` и `gamePath=F:\Enderal - Shattered World`. В этом каталоге `SkyrimSE.exe` `1.5.97.0`, `skse64_1_5_97.dll` `2.0.20`. HouseCARL `2.1.2+ed5a9fb7f05f3be57837410435efe286f471e6c6` разрешил `1 473` плагины, в том числе `1 462` явно отмеченных и `11` неявных мастеров/CC, плюс `22` неактивных. `2 775` активных и `367` неактивных модов в отчёте совпадают с подсчётом строк `+/-` без `4/27` разделителей MO2. Версия Skyrim относится к настроенному exe, а название папки профиля описывает коллекцию пользователя. |

Для Starfield `SHA256(Default/plugins.txt)` — `bea1f816d8f395c25d16b0a94b45b346cee6630ef41834e66fdeb48b219bc60c`, `SHA256(Default/modlist.txt)` — `64cc3ebf3b3c2239908857b6621f4f9b3a63146ced177ce1cfd7c8b381b31d38`. Списки профиля целиком не публикуются.

## Проверка записей

`probe.py` читает пять файлов из переданного каталога. Подготовить отдельные копии `Data/Starfield.esm`, `Data/SFBGS004.esm`, `Tools/ContentResources.zip`, а также двух плагинов профиля из следующего раздела. Запустить в PowerShell с Python 3.12:

```powershell
python -B ./probe.py 'C:/path/to/copied-input'
```

Скрипт обходит границы 24-байтовых major records и `GRUP`, учитывает zlib-сжатие и `XXXX` на выбранных записях. Он проверяет рёбра, два `XLKR` pivot, заголовок `VMAD`, `RDIF` погоды, `CTDA` сцены, пути анимации и материалов, компонент Rev8 и исходную сигнатуру `ConditionForm.IsTrue`. Поиск передаёт владельца `CELL` для вложенных записей. Декодирование привязано к этой выборке. В `RDIF` погоды скрипт ищет поле `pClouds` в декларации `BGSWeatherSettingsForm`, подтверждает индекс `6`, затем проверяет значение в известном `DIFF`. Эту проверку нельзя применять как общий алгоритм переписывания FormID.

| Копия | SHA-256 |
| --- | --- |
| `Starfield.esm`, 1 457 098 709 байт | `1dabed00c3f4282dd3bb54d2e9601e40b577d8742d078b7ccef203adbfef0da7` |
| `SFBGS004.esm` | `2637ff51120c013e0742132f6e6b2c795a48c02a23feffea0e5eec531808c41d` |
| `ContentResources.zip` | `b5f3f66d6041193c2db139c50a8a4a2da7a80c862a95ba5eec929c7a2c42983c` |
| `CompleteWeatherOverhaul.esm` | `8a6408022c89eec7ad8911f4a729f903d8d75deaab64cee54f9e8986454afb6c` |
| `MergePatch.esm` | `686ccbde36d01a0c4a12cdf6b21a51244128f4c4ca4c0328e0eaa87e903c614e` |

Для записей из основного мастера в этой проверке наблюдалась form version `581`. Заголовок `TES4.HEDR` физически содержит float приблизительно `0.96`. Версия в `BETH` у `WeatherPartlyCloudyList` равна `4`. Pivot LC107 содержит `VMAD version=6, object format=2`. В заголовках выбранных модулей встречаются другие значения. Например, `MergePatch.esm` имеет header form version `576`, а override климата — `582`.

## Конфликт климата в локальном профиле

У `Default` обе позиции отмечены в `plugins.txt`. `CompleteWeatherOverhaul.esm` найден в enabled `mods\Complete Weather Overhaul` и находится на строке 29 `loadorder.txt`. `MergePatch.esm` из `overwrite` находится на строке 216. У этих двух файлов первый master — Starfield. Сопоставлен `CLMT 00310DB1` `ClimateUniqueCydonia`. `WSLT` прочитан как массив троек `(FormID, вес, global)`. В этих записях global равен нулю.

| Поставщик | Form version | `WSLT`, ID/вес в сохранённом порядке |
| --- | --- | --- |
| `Starfield.esm` | 581 | `00310DB8/50, 0031FC49/40, 0031FC4A/10` |
| `CompleteWeatherOverhaul.esm` | 582 | `00310DB8/50, 0031FC49/40, 0031FC4A/10` |
| `MergePatch.esm` | 582 | `000C3048/5, 000C3049/5, 000C304C/5, 00310DB8/40, 0031FC49/35, 0031FC4A/10` |

В CWO поле `WSLT` этого климата совпадает с мастером, хотя в файле присутствует override формы. Поздний слой меняет и состав, и веса. Это наблюдение о поле внутри записи. Авторский замысел и итог всего профиля требуют отдельного контекста.

Дополнительные контрольные выборки включали `CompleteWeatherOverhaul_ShatteredSpace.esm`, `ZYC_TauGourmet_Weather.esm`, `RRLNA - Rabbit's Real Lights New Atlantis.esm` и `Real Water HD 2.esm`. Последний файл содержит только `TES4`, а `Real Water HD 2 - Textures.ba2` присутствует в `archives.txt`. Отсутствие `WATR` в модуле поэтому совместимо с заменой текстур. Применённые архивные победители этого мода не проверялись.

## Проверка ресурсов

Для `Animations`, `Materials`, `Misc` и `Shaders` скопированы архивы. Для крупных `Meshes` и `Textures` сняты копии таблиц имён BA2 и выбранных GNRL-чанков. У `BTDX` имя формата в смещении 8, число элементов в 12, 64-битный адрес таблицы имён в 16. Таблица содержит имя с 16-битной длиной на каждый элемент. В BA2 GNRL v2 первая 36-байтная запись начинается на смещении 32, адрес/packed size/unpacked size находятся на смещении 16 внутри неё. Выбранные смещения приведены ниже для независимого повторения. На копиях применены декомпрессия zlib и сверка размера. [Реализация xEdit/BSArch](https://github.com/TES5Edit/TES5Edit/blob/7aeb22b65f855fd910056c404b16f040d231edd3/Core/wbBSArchive.pas#L1556-L1612)

| BA2 | Ресурс и индекс с нуля |
| --- | --- |
| `Starfield - Animations.ba2` | `meshes/animtextdata/tables/graphs/human_root.agx` `43539`, `shiproot.agx` `43659`, `meshes/ships/discovery/characterassets/skeleton.rig` `46445`, `…/npcmwalterstroud/rxt_00af6f09.af` `28239` |
| `Starfield - Misc.ba2` | `scripts/conditionform.pex` `1066`, `scripts/lc107credtankshelfrefscript.pex` `1291` |
| `Starfield - Materials.ba2` и `Starfield - Shaders.ba2` | `materials/materialsbeta.cdb` `0` и `shadersfx/shaderspc_dx12_105.fxp` `0` соответственно |
| `Starfield - Textures05.ba2` | `textures/common/plastic/plasticdirty01_color.dds` `772`, `…/gobos/lgt_gobo_slatsthintileableaberrated_color.dds` `3175`, `…/lensflares/lenssoftreflectionround02_color.dds` `3323` |
| `Starfield - Textures10.ba2` | `textures/sky/cloudshadows/cloud_shadows_partlycloudy_02b_opacity.dds` `2835`, `textures/water/wavessoft_normal.dds` `3041` |

Извлечённые чанки для двух независимых представлений:

- `meshes/setdressing/caution/caution_cone01static.nif`, `Meshes01.ba2` индекс `20968`, тройка `(637486694, 6868, 14931)`. SHA-256 NIF `981229be12eec6cf94d277315294c857abc36a27e1b51aa4f132129928c7461c`. У того же пути в `MeshesPatch.ba2` индекс `13306`, тройка `(147349950, 6867, 14931)` и SHA-256 `ef1badb678d05d27aa903feff42d2d977d74b76652978d2575d6e4a56ba2135c`. Обе копии содержат перечисленные в [цепочке](chains.md#записи-окружения-и-ресурсы) имена блоков, материалы и `TAG0`. Совпадающий путь и отличающиеся байты показывают отдельную поверхность разрешения VFS.
- `meshes/water/water16m1mdepth.nif`, `Meshes01.ba2` индекс `31588`, тройка `(743321833, 3345, 6854)`. SHA-256 NIF `c352cc25940840358d5f92b8e1624491922ad02d4bff6294ff02552147c52a6c`. В файле наблюдались `WaterPlaceholder.mat` и физический tagfile.
- `scripts/conditionform.pex` и `scripts/lc107credtankshelfrefscript.pex` извлечены из `Misc.ba2`. У второго видны имена `GetLinkedRef`/`GetLinkedRefChain`. Соответствующие вызовы подтверждены по исходнику из `ContentResources.zip`. PEX не декомпилировался.

Локальные пробы читали файлы и извлечённые данные. CK, игровое сохранение, runtime expansion и семантический round-trip в другом load order не запускались. Репорты проблем и исправлений инструментов атрибутированы в [фактах](findings.md#совместимость-инструментов-и-конфликты). В материалы включены идентификаторы, хеши и пути для повторения. Игровые бинарные ресурсы хранятся в исходных установках.