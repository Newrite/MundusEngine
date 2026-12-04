# Регрессии native Records

Проверки опираются на текущий [контракт нативного каталога](../records-materials.md). Историческая спецификация первого среза доступна в Git по ревизии `f502d9d9f7ac69fdcca419999e7dfa8eefbecc7f`. Для новой поставки использовать актуальные WorldIndex, скомпилированный Core и пакеты профиля.

Сборки запускаются с закреплённым toolchain, locked release и максимум двумя jobs. Нативные прогоны выполняются после сборки и последовательно. Сохранить принятый профиль, версию бинарника, эффективные quality settings и отдельные каталоги outputs для baseline и overrides.

## Portal Lab

| Контроль | Наблюдаемый результат |
| --- | --- |
| Принятые определения | Открыть Game на упакованном мире. До room admission запросить Weapon `mundus.base:0x2` и Object `mundus.base:0x10`. Проверить ключи, поставщика, локальные привязки и ссылки, опираясь на read receipts. |
| Материалы и редактор | В профиле со штатным модом sculpture и obelisk используют общую изменённую поверхность. Jamb и колонна сохраняют mosaic по своим ссылкам. Пересечь портал, выбрать размещение в loose Editor. Packed-only Records Editor отдельно проверяет override, undo/redo, save и reopen. Неготовый или неверный кандидат оставляет принятый снимок. |
| Геометрия MREC-only | Полный Put `0x10` выбирает готовый `obelisk.mesh` при прежнем Material. Использовать тот же pack и startup grants, без per-ID операций и стороннего room selection. Холодный запуск сам обнаруживает обе зависимые комнаты. Повторный запуск переиспользует актуальные продукты. Проверить lookup и новые bounds трёх sculpture placements до допуска и после выгрузки. Графический контроль на Vulkan отдельно проверяет их вид, фактические draw bindings и прежние независимые obelisk/floor definitions. |
| Принадлежность сцены | При чтении через loose или unpaged packed VFS запрос `courtyard` принимает её собственную сцену. Если по тому же ключу лежит корректный payload существующей `observatory`, загрузчик сообщает оба ID до подготовки комнаты. [Регрессионный тест read_runtime](../../crates/mundus-viewer/src/stream.rs) |
| Независимая комната | Для маленькой комнаты без sculpture сравнить ключи подготовки, page и locator backing, canonical reads и регенерации при том же MREC Put. Совпадающая итоговая геометрия сама по себе reuse не доказывает. |
| Локальность и активные поколения | RGB и origin правки не меняют ключи пространственной authority. Per-ID Put/Remove сохраняют адресный контракт placement. Старый открытый reader удерживает своё состояние, новый Stream отклоняет старый ticket. |
| Отказы | Проверить прежние версии заголовка и Texture, отсутствующую или удалённую цель, несовместимый SchemaId, неверный VFS key и technical layout, роли Texture, полную форму ветви geometry, размеры, tier bindings и выход transformed bounds за пространство. Диагностика указывает источник отказа. |

[Тесты каталога](../../crates/mundus-world/tests/records_native.rs) · [MSF receipts](../../crates/mundus-cook/tests/records.rs) · [Сценарии Portal Lab](../../tools/verify_records_slice.py) · [Vulkan geometry control](../../tools/verify_records_geometry_vulkan.py).

## Дополнительные входы

Alpha Lab проверяет opaque, mask и blend. RTGI Wall, Scene Probe, Volumetric Fog и Volumetric Spot проверяют свои обычные потребители. Coastal Highlands покрывает визуальные и теневые forest-продукты и восстановление private authority. Расширенный корпус проверяет разделяемый PBR backing, Exterior Stress — также skinned input. Использовать штатные генераторы и штатные пути открытия cooker, Game и Editor. [Генераторы и инструменты](../../tools/README.md) · [Нагрузки и измерения](../benchmarks.md).

На большом мире отдельно фиксировать время открытия Records, native preparation, удержанную память и дополнительный пик. Измерять обнаружение затронутых пространств, реальные canonical reads, регенерации и публикации, а также повторный запуск с валидной подготовкой. Одинаковые content и quality settings обязательны для сравнения. Покадровые измерения нужны при конкретном риске или наблюдаемой регрессии.
