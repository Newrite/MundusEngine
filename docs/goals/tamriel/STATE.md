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
| GIT | OPEN | Локальный baseline, рабочая ветка, команды запуска и проверка ignore. |
| INPUT, WORLD | BLOCKED | Требуется иной набор данных и согласованная смена цели для завершения исходной задачи. |
| COOK, PACK, VISUAL, STREAM, TEXTURE, PERF, START | OPEN | Проверить независимые контракты и явно отметить часть приёмки, требующую исходного мира. |
| PORTAL, EDITOR, IDENTITY, QUALITY | OPEN | Результаты на конкретном commit с проверками реальных файлов и runtime. |

## Работа и исполнители

| Направление | Владелец | Статус |
| --- | --- | --- |
| Git, план, интеграция | Корневой агент | Пустой Git создан на `main`. Проверены исходные ignore-правила. |
| Материалы по streaming, cook и упаковке | `stream_research` · Sol / medium | Чтение локальных источников, без изменений checkout. |
| Архитектура портала и стек Bevy | `portal_research` · Astra / high | Чтение локальных источников, без изменений checkout. |

## Следующее действие

Проверить и зафиксировать исходный baseline. По результатам исследований зафиксировать контракт, план и проверяемые срезы перед выдачей задач в worktrees.
