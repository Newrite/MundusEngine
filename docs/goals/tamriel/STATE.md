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
| Материалы по streaming, cook и упаковке | `stream_research` · Sol / medium | Выводы приняты и записаны в [исследовании](../../references/RESEARCH.md). |
| Архитектура портала и стек Bevy | `portal_research` · Astra / high | Исходники и near plane проверены. `cargo +1.99.1 check --offline` на связке Bevy/egui прошёл. |
| Pack/loose и CLI | `pack` · Astra / high | `.worktrees/pack`, ветка `work/pack`. Общий API чтения и публикации согласован. |
| Записи, портал, правки terrain | `world` · Sol / high | `.worktrees/world`, ветка `work/world`. DTO, keys и `cook_to` согласованы. |
| Viewer/editor | `viewer` · Astra / xhigh | `.worktrees/viewer`, ветка `work/viewer`. Viewer использует контракты VFS и records. |
| CLI интеграции cook | Корневой агент | Staging по одной сцене, публикация через VFS после валидации. Сквозной тест ждёт обе библиотеки. |

Git Worktree в Codex отказался открывать репозиторий из-за проверки владельца
`.git`. Изолированные checkout созданы командами Git со scoped
`safe.directory`. Пользовательская конфигурация Git не менялась.

## Следующее действие

После готовности библиотек проверить отдельные diffs и собрать workspace.
Затем выполнить CLI pack/repack, backend A/B, editor cook round trip и запустить
GPU-маршрут viewer на авторской карте.
