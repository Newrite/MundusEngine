# Состояние цели

```text
COORDINATOR MODE ACTIVE (this session only; workers do not inherit it)
Skill: F:/MundusEngine/.agents/skills/coordinator-mode/SKILL.md
Journal: F:/MundusEngine/docs/goals/tamriel/STATE.md
Executors: gpt-6.2-sol / medium-high, gpt-6.2-astra / high-xhigh
After any compaction, reset or resume: reread the skill and the journal before anything else.
```

## Приёмка

[Задание](../../../MUNDUS_GOAL.md) и [критерии](ACCEPTANCE.md) остаются исходными. Воспроизведение конкретного мира Skyrim и его ассетов недоступно для выполнения. Независимые подсистемы движка проверяются на оригинальных инженерных данных. Результаты этих проверок не закрывают критерии полноты Tamriel.

| Критерий | Статус | Условие обновления |
| --- | --- | --- |
| GIT | OPEN | Baseline `ed577b6571`, ветка `goal/engine-foundation`. Команды движка появятся при интеграции. |
| INPUT, WORLD | BLOCKED | Требуется иной набор данных и согласованная смена цели для завершения исходной задачи. |
| COOK, PACK, VISUAL, STREAM, TEXTURE, PERF, START | OPEN | Проверить независимые контракты и явно отметить часть приёмки, требующую исходного мира. |
| PORTAL, EDITOR, IDENTITY, QUALITY | OPEN | Результаты на конкретном commit с проверками реальных файлов и runtime. |

## Работа и исполнители

| Направление | Владелец | Статус |
| --- | --- | --- |
| Git, план, интеграция | Корневой агент | Baseline проверен. [Дизайн](FOUNDATION.md) и [план](../../superpowers/plans/2026-11-19-engine-foundation.md) записаны и сверены. |
| Материалы по streaming, cook и упаковке | `stream_research` · Sol / medium | Локальные материалы и Flax просмотрены. Ожидается сравнение форматов. |
| Архитектура портала и стек Bevy | `portal_research` · Astra / high | Локальные материалы и исходники зависимостей просмотрены. Точное поведение near plane проверено по коду. |
| Pack/loose и CLI | `pack` · Astra / high | Исполнение задачи 1 после создания worktree. |
| Записи, портал, правки terrain | `world` · Sol / high | Исполнение задачи 2 после создания worktree. |

## Следующее действие

Создать изолированные worktrees из ветки плана. Запустить независимые задачи VFS
и records. Затем проверить интеграцию на настоящих файлах и запустить viewer.
