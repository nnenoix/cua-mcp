# Живая приёмка в Claude Code

Эталонная задача (вход, поиск, сортировка, корзина, оформление, номер заказа) на локальной фикстуре магазина, которую решает настоящий Claude Code (`claude -p`) только инструментами cua.

```powershell
cargo build --release
python bench\accept\run.py
```

Скрипт поднимает фикстуру (`cua-bench site`) и FocusWatchdog (`cua-bench watch`), запускает Claude Code на отдельном экземпляре cua-mcp (`CUA_INSTANCE=cua-accept`, HTTP выключен), а в конце печатает вердикт watchdog и разбор по вызовам: что вызвано, сколько байт вернулось, итог, время и стоимость. Свой мастер и фикстуру скрипт останавливает сам. `--model <имя>` выбирает модель.

- `prompt.txt` — текст задачи (`{URL}` подставляется).
- `analyze.py` — разбор `stream-json` любого прогона: `python bench\accept\analyze.py run.jsonl`.
