# Отметки показа Vulkan в оконном FIFO

19 ноября 2026 года отдельный Win32 Vulkan swapchain на RTX 4070
с драйвером 621.14 и loader 1.4.357 отправил 180 кадров с уникальными
PresentId2. Из них драйвер вернул 174 полных записи. Каждый timestamp
`IMAGE_FIRST_PIXEL_OUT` равен нулю. `IMAGE_FIRST_PIXEL_VISIBLE`
поверхность не объявила. Значения `QUEUE_OPERATIONS_END` пригодны для
анализа очереди Vulkan. Интервал фактического показа остался без данных.
[Определения этапов](https://docs.vulkan.org/refpages/latest/refpages/source/VkPresentStageFlagBitsEXT.html) ·
[Недоступные отметки](https://docs.vulkan.org/refpages/latest/refpages/source/VkPastPresentationTimingEXT.html)

Проба рисовала только заливку, использовала обычное активное окно и
FIFO с тремя изображениями. Windows ограничила запрошенную область
3440×1440 до 3440×1421. Единственный предусмотренный запасной вариант
дал 3408×1355 целиком в пределах основного DISPLAY1 с режимом
3440×1440 при 120 Гц. Размер области, монитор и foreground проверены
перед и после всех 180 отправок. Режим монитора не менялся.

| Условие | Результат |
| --- | --- |
| `VK_EXT_present_timing` | Rev. 3, маска default и FIFO `0x5` |
| Swapchain и часы | FIFO, один домен `PRESENT_STAGE_LOCAL`, оба счётчика метаданных `1` в течение захвата |
| `QUEUE_OPERATIONS_END` | 174 положительные монотонные отметки, ID 1–174 |
| Интервал завершения очереди | 173 пары соседних ID, p50/p95/p99/max 16,965/17,244/17,991/18,006 мс |
| `IMAGE_FIRST_PIXEL_OUT` | 174 нуля из 174 полных записей |
| Результат отсутствует к 8 с | ID 175–180 |
| Завершение | Все 180 present fences подтверждены, swapchain и окно закрыты, код 0, watchdog не сработал |

Разрешение на локальный форк позволяет добавить эту телеметрию в
`wgpu-hal` 30.0.2, где создаётся swapchain и передаётся `VkPresentInfoKHR`.
Оставляем зависимость как есть при текущих результатах. В этом оконном
режиме драйвер не вернул пригодных отметок вывода, поэтому такой патч
пока не подтвердит темп фактического показа viewer. Обычные замеры
viewer, время готовности GPU и результаты PresentMon сведены отдельно.
[Реализация swapchain](https://docs.rs/crate/wgpu-hal/30.0.2/source/src/vulkan/swapchain/native.rs) ·
[Горизонтальный маршрут](PLACEMENT_BVH_LAYOUT_EVIDENCE.md)

Проба использовала исходники из `artifacts/native-presentation/probe`
отдельно от viewer на проектном commit `d35d89f`. Offline release и
тест раскладки Vulkan ABI Win64 прошли до запуска.

| Локальный артефакт | SHA-256 |
| --- | --- |
| `target/release/mundus-native-present-probe.exe` | `F60F97DED33BA2AC51D8EF2E17447A2D6C562E159DADD0C28534BB89374EE128` |
| `runs/standalone-fifo-01/trace.tsv` | `64C47D9E90F9D737DEA0CBFCDF3462E0E6142D41E3796F8CB0957D89279A0653` |
| `verify-probe.py` | `54EB0BBC20F335FC37BFDB7130C8ACEB207441E9AE4DE65533D4CA3FADF9204B` |
| `runs/standalone-fifo-01/verification.json` | `6254ED4D60A172E302E6A17A1BFA2134113ACA82310363A880C6879533979F4D` |

`runs/standalone-fifo-01/verification.json` хранит сводку по этапам,
`provenance.json` содержит пины бинарника, loader и файлов исходника.
Все 753 poll, а также начальные и конечные счётчики проверены по сырому
журналу, включая время до появления первого положительного timestamp.
