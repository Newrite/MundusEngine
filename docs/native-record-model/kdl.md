# Примеры KDL для definitions и переопределений

Синтаксис ниже использует KDL 2.0 и существующие конструкции Mundus. Показан предлагаемый дескриптор версии 2 для `Core.ObjectDefinition`, доменного имени опубликованного типа `mundus.native.base-object`. Тег `6` новый. Теги `1..5` от прежних полей остаются зарезервированными. Игровой компонент и его цель иллюстрируют следующий этап. [Каталог](catalog.md)

## Схема объекта и игровой компонент

Первый дескриптор принадлежит Core. Схема проверяет `mesh` как `text`. Native-подготовка разрешает это значение как логический VFS-ключ. `material` — обязательная типизированная ссылка на Material. Опущенные `tiers` дают материал definition для всех геометрических уровней, а указанные связывают отдельные существующие варианты меша с материалами. `extensions=#true` разрешает применимые компоненты чужих пакетов.

```kdl
record "mundus.native.base-object" 2 extensions=#true {
    field 6 "visual" "struct" {
        field 1 "geometry" "struct" {
            field 1 "kind" "enum" {
                case "mesh"
                case "box"
                case "sphere"
                case "cylinder"
            }
            field 2 "mesh" "text" optional=#true
            field 3 "sizeMeters" "list" optional=#true min=3 max=3 {
                item "f32" min=0.0
            }
            field 4 "radiusMeters" "f32" min=0.0 optional=#true
            field 5 "heightMeters" "f32" min=0.0 optional=#true
        }
        field 2 "material" "ref" target="mundus.native.material"
        field 3 "tiers" "list" optional=#true {
            item "struct" {
                field 1 "level" "u32" min=1
                field 2 "material" "ref" target="mundus.native.material"
            }
        }
    }
}
```

Вторая схема иллюстрирует контракт, которым владеет Game. Отсутствие `example.game.harvest` означает отсутствие соответствующей возможности. При наличии компонента потребитель получает обязательную ссылку `reward` и количество в штуках от 1 до 65535. Опущенное `count` даёт эффективное 1 и сохраняет авторское отсутствие. Game должен сам распознать конкретный контракт, проверить применимость для своего игрового контекста и подготовить данные. Схема компонента не запускает сбор и не создаёт состояние экземпляра.

```kdl
record "example.game.harvest-reward" 1 {
    field 1 "label" "text"
}

component "example.game.harvest" 1 {
    applies-to "mundus.native.base-object"
    field 1 "reward" "ref" target="example.game.harvest-reward"
    field 2 "count" "u16" min=1 optional=#true default=1
}
```

## Два полных `Put` одного ключа

Фрагмент пакета Game показывает sculpture с опубликованным ключом и прямоугольный courtyard floor с иллюстративным новым ключом. Для пола показан размер из World V8. Ключи новых material для пола и Paint условны и должны быть выданы из ledger при переносе. Пример конфликта на sculpture синтетический. `example.paint` меняет материал, а `example.harvest-mod` добавляет игровой компонент и повторяет исходный visual. Вознаграждение в примере — `example.game-rules:0x1` типа `example.game.harvest-reward` с `label "Fruit"`, опубликованное будущим пакетом игрового контракта (для проверки используется тестовый поставщик этого дескриптора).

```kdl
package "mundus.base" version=1 release=1 next="0x25" {
    requires "mundus.core" 1
    put "mundus.base:0x10" "mundus.native.base-object" version=2 {
        struct "visual" {
            struct "geometry" {
                field "kind" "mesh"
                field "mesh" "world/portal-lab/meshes/sculpture.mesh"
            }
            field "material" "mundus.base:0x1"
        }
    }
    put "mundus.base:0x22" "mundus.native.base-object" version=2 {
        struct "visual" {
            struct "geometry" {
                field "kind" "box"
                list "sizeMeters" {
                    item 21.0
                    item 0.4
                    item 13.0
                }
            }
            field "material" "mundus.base:0x23"
        }
    }
}
```

```kdl
package "example.paint" version=1 release=1 next="0x1" {
    requires "mundus.core" 1
    requires "mundus.base" 1
    put "mundus.base:0x10" "mundus.native.base-object" version=2 {
        struct "visual" {
            struct "geometry" {
                field "kind" "mesh"
                field "mesh" "world/portal-lab/meshes/sculpture.mesh"
            }
            field "material" "mundus.base:0x24"
        }
    }
}
```

```kdl
package "example.harvest-mod" version=1 release=1 next="0x1" {
    requires "mundus.core" 1
    requires "mundus.base" 1
    requires "example.game-rules" 1
    put "mundus.base:0x10" "mundus.native.base-object" version=2 {
        struct "visual" {
            struct "geometry" {
                field "kind" "mesh"
                field "mesh" "world/portal-lab/meshes/sculpture.mesh"
            }
            field "material" "mundus.base:0x1"
        }
        component "example.game.harvest" {
            field "reward" "example.game-rules:0x1"
        }
    }
}
```

При порядке Paint → Harvest выигрывает полный `Put` Harvest с исходным материалом `0x1`. При обратном порядке выигрывает Paint с материалом `0x24` и без компонента. При обоих порядках сохраняются ключ и закреплённый тип. Для совмещения автор выпускает полный `Put` с обеими правками и прямыми зависимостями от использованных пакетов. Инструмент может показать конфликт и предложить такой черновик для подтверждения. `remove "mundus.base:0x10" "mundus.native.base-object" version=2` — операция пакета для всего ключа, подчинённая тому же порядку. Живая обязательная или присутствующая опциональная ссылка на удалённый ключ приводит к отклонению эффективного графа Records. Снять только компонент можно полным `Put` с его отсутствием.

## Границы языка

- Для неоднократных частей одного объекта подходит `field … "list"` с `item "struct"`; в данных это `list` с несколькими `struct`. Упорядоченность списка поддерживается, уникальность полей-идентификаторов в разных элементах относится к проверке конкретного контракта. У каждого record-level `component` в записи допускается одна копия каждого типа. У элемента списка своя позиция в значении, а единица override у всей записи одна.
- Закрытый native-компонент может быть `optional`-структурой фиксированных полей или компонентом, явно допущенным дескриптором записи. Через `extensions` подключаются валидируемые данные известных пакетов. Допуск компонента в Records сам по себе не даёт ему native-смысл. Предложение позволяет целевым потребителям проецировать только распознаваемые контракты и сохранять прочие допустимые компоненты при чтении и редактировании.
- Существующие `bool` и закрытые `enum` выражают одиночные признаки и взаимоисключающие режимы. KDL-компилятор проверяет форму и скалярные диапазоны. Native-проекция валидирует точный набор полей по `kind`, положительность размеров (числовой `min=0.0` включает ноль), уникальность `level` и существование соответствующих вариантов. Индекс подготовки адресует tier по номеру, KDL-export сохраняет порядок авторского списка. Проверка VFS-ресурса и активация возможности принадлежат потребителям.

## Проверка на `5641219fbeaf978d1d340026c7ee0bd98542b509`

`cargo build --release --locked -p mundus-cook` завершился успешно. Для `records-compile` во временный профиль подставили пять блоков KDL выше и добавили небольшие записи целей ссылок. Core экспортировал Material v1 и ObjectDefinition v2, игровые правила экспортировали компонент и тип награды. Успешные `records-verify` на Core, Game, Rules, Paint и Harvest подтвердили совпадение дескрипторов и точных импортов. `records-export` для Harvest сохранил ссылку `reward` и авторское отсутствие `count`.

В негативной проверке выигравший `Remove` материала `0x24` оказался допустим при Paint → Harvest. При Harvest → Paint компиляция отклонила профиль с `visual.material targets removed mundus.base:0x24`. Незнакомое значение `kind "cone"` отклонено как недопустимое значение enum. Вариант `kind "box"` с оставленным `mesh` и без `sizeMeters` прошёл структурную проверку. Чтобы отклонить его при публикации, будущий native-контракт должен добавить проверку связки полей. Game и Editor для этих проверок не запускались. Native-подготовка геометрии, активация игровой возможности и публикация рабочего среза здесь не проверялись. [Компилятор схем](../../crates/mundus-records/src/schema/kdl.rs) · [Команды Records](../records-installation.md#publish-and-inspect-a-mod)
