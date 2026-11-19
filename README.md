# Mundus Engine

Основа Rust-движка на Bevy с общими records, VFS, cooker и редактором.
В репозитории есть авторская карта Portal Lab из двух пространств.
Статус проекта и доказательства проверок находятся в [журнале цели](docs/goals/tamriel/STATE.md).

## Сборка

Запускайте из корня проекта. Версия Rust зафиксирована в
`rust-toolchain.toml`. Графический запуск требует рабочий адаптер для wgpu.

```powershell
cargo build --locked --workspace
cargo test --locked --workspace
```

## Portal Lab

```powershell
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab
cargo run --locked -p mundus-viewer -- --pack local-data/portal-lab
```

Исходные текстуры Portal Lab находятся в `data/portal-lab-texture-sources/`.
Команда `mundus-cook texture INPUT.png OUTPUT.rgba8` преобразует sRGB PNG
в плотно упакованную цепочку mip. Запись текстуры в индексе V3 хранит
относительный ключ ресурса и размеры исходного уровня.

Записи пространств V3 задают конечные поверхности воды, участки травы
и направленный свет. Трава использует высоту и материал terrain после
применения правок редактора.

Автоматический маршрут сохраняет PNG, состояния и интервалы кадров
в `frames.csv`, а также render spans в `render.csv`. Каталог результата
выбирается отдельно для каждого запуска.

```powershell
cargo run --locked -p mundus-viewer -- --pack local-data/portal-lab --route artifacts/portal-lab --load-delay-ms 60
```

Для редактирования откройте авторские записи и отдельный слой правок.
Правая кнопка мыши управляет обзором, WASD перемещает камеру, Q/E меняют
высоту, Shift ускоряет. O закрывает или открывает связь во время проверки.

```powershell
cargo run --locked -p mundus-viewer -- --loose data/portal-lab --editor local-data/portal-lab-edits
```

После сохранения повторный cook включает слой редактора в pack.
Cooker проверяет входные данные и переиспользует готовые продукты
неизменившихся пространств. Вывод показывает `built` и `reused`.

```powershell
cargo run --locked -p mundus-cook -- data/portal-lab local-data/portal-lab local-data/portal-lab-edits
cargo run --locked -p mundus-viewer -- --pack local-data/portal-lab
```

## Упаковка файлов

`mundus-pack` публикует готовые файлы с каноническими логическими именами.
Для преобразования авторских records и применения правок используйте
`mundus-cook`.

```powershell
cargo run --locked -p mundus-vfs --bin mundus-pack -- pack data/portal-lab local-data/raw-example
cargo run --locked -p mundus-vfs --bin mundus-pack -- repack data/portal-lab local-data/raw-example
```

Контейнер, loose mounts и правила приоритета описаны в
[дизайне основы](docs/goals/tamriel/FOUNDATION.md).
