# Deferred import scope

The world milestone is deferred. The inventory below records the local installation examined during the foundation stage. Verify the installation and regenerate hashes before using it as an import input. See [requirements](requirements.md#import-and-world-identity).

По указанному в цели пути `S:\SteamLib\steamapps\common\Skyrim AE`
доступен `SkyrimSE.exe` версии файла и продукта `1.6.1170.0`. Рядом
в библиотеке Steam есть manifest приложения 489830, build ID 24914197.
Он называет каталог `Skyrim Special Edition`, поэтому версия конкретного
экземпляра взята из самого EXE.

В физическом `Data` обнаружены 7 ESM, 3 ESL и 24 BSA. Все десять
заголовков plugins содержат `TES4`, Form Version 44. У пяти базовых
masters `HEDR` версии 1,71. У всех 24 архивов сигнатура `BSA\0` и
версия 105. Заголовок проверен по `SkyrimModHeader.xml` из локального
Mutagen `b55de3715229bca562f99baa3dcae5c001f812d7` и
`Core/wbDefinitionsTES5.pas` из xEdit `d1960eaf5699da3bdd56447a561daac9511efbb1`.

Порядок кандидатов ниже удовлетворяет каждой зависимости `MAST`
у пяти базовых файлов. SHA-256 повторно сверены через `Get-FileHash`.
Состав физического `Data` проверен напрямую, активный порядок MO2
к этой инвентаризации не применялся.

| Порядок кандидатов | Объявленные `MAST` | SHA-256 |
| --- | --- | --- |
| `Skyrim.esm` | — | `2bbc77fdec35a70ef96b710f8c525e50a1db9e63e11a391a0eb9ee8f56d36107` |
| `Update.esm` | `Skyrim.esm` | `c1795e0a1218da45dbfd523f064f1857b42805c49714c46091e75277e525aed9` |
| `Dawnguard.esm` | `Skyrim.esm`, `Update.esm` | `1bda804009a21228acf6b30aa6aa7a692b247ff8a0313fe9aa69b3617ed4a6c4` |
| `HearthFires.esm` | `Skyrim.esm`, `Update.esm` | `ad4ca9f32c81e7ddd3e39ec95e03b07841f20712989e598778442ea69b6e6a97` |
| `Dragonborn.esm` | `Skyrim.esm`, `Update.esm` | `5f44f343552688c04f73bf83de58b90f70c7376b133fbbcb56b6fe33acf8778b` |

Отдельные Creation и Resource Pack в `Data` перечислены в полном
локальном manifest. У пяти базовых masters зависимостей от них нет.
Manifest содержит архивные имена, физические объёмы, версии заголовков,
зависимости и SHA-256 всех десяти plugins. Он и проверочный скрипт
лежат в `artifacts/input-skyrim-ae-header-audit`. SHA-256 `inputs.json`
`f668ce31cf99a8043051011e499afb7a3db5fb24b80e199f34aebd337307c7a2`.

```powershell
python -X utf8 -B artifacts/input-skyrim-ae-header-audit/read_headers.py 'S:/SteamLib/steamapps/common/Skyrim AE/Data'
```

Проверены свойства установки и верхние заголовки. Статус INPUT остаётся
открытым для полномасштабной приёмки. Полные SHA-256 архивов,
инвентаризация worldspaces и состояния deleted/disabled/override
не подтверждены. Из этой установки не сформирован cooked dataset.
