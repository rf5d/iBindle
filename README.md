<p align="center"><img src="assets/icon-256.png" width="128" alt=""></p>

# iBindle

**Free, open-source backup for iCloud Drive on the Mac — including files that live only in the cloud.**

Time Machine and most backup tools skip iCloud Drive files that macOS has offloaded
("Optimize Mac Storage"). iBindle downloads them in small batches, backs them up and
returns them to the cloud, so the backup is complete without filling your disk.

- **Backup:** encrypted, deduplicated snapshots in the standard [restic](https://restic.net)
  format, so they can always be restored with restic itself. Resumable: a multi-day first backup
  survives sleep, reboots and network drops. Old snapshots can be thinned out by a rule.
- **Mirror:** a plain copy you can browse in Finder, one-way from iCloud. Files deleted or
  replaced in iCloud go to a dated archive folder instead of disappearing.
- **Storage:** external disk, NAS / SMB share, SFTP, S3-compatible (AWS, Backblaze B2,
  Cloudflare R2, Wasabi, MinIO…), WebDAV, restic REST server.
- Native macOS app written in Rust (`objc2`): any number of backup jobs, each on its own
  schedule, a main window and a menu bar icon, plus a command-line tool.

Interface languages: English and Russian (follows the macOS language, or the one chosen in iBindle → Settings…). License: GPL-3.0-or-later.

iCloud and iCloud Drive are trademarks of Apple Inc., registered in the U.S. and other countries.
iBindle is an independent project and is not affiliated with or endorsed by Apple.

---

## По-русски

Бесплатная программа с открытым кодом для бэкапа iCloud Drive на Mac, включая файлы,
которые хранятся только в облаке.

### Два режима

**Бэкап (снапшоты).** Формат restic, шифрование, история версий. Идёт пачками,
переживает любые прерывания и продолжает с места остановки. Облачные файлы скачиваются
пачками и выгружаются обратно в фоне.

**Зеркало.** Обычная копия файлов в папке, видна в Finder. Строго в одну сторону:
iCloud → копия. Что делать с файлами, удалёнными или перезаписанными в iCloud, пользователь
**обязан выбрать явно** при первом использовании папки:
- архив на N дней: файлы уходят в `_Archive/<дата>/` и удаляются через N дней;
- хранить всегда: то же, без очистки;
- удалять сразу: только с дополнительным подтверждением.

Перед копированием программа проверяет ограничения файловой системы цели (FAT32, exFAT,
SMB: имена, размер файлов больше 4 ГБ, совпадение имён без учёта регистра) и пропускает
то, что цель не может хранить, заранее сообщив об этом. Символические ссылки зеркало не
копирует (сообщает о них); снапшоты их сохраняют.

Ни снапшоты, ни зеркало не включают `.DS_Store` и корзину iCloud Drive (`.Trash`).

### Приложение

Работа строится из **заданий**: каждое задание — это папка iCloud (или весь iCloud Drive)
и место назначения, со снапшотами или зеркалом. Заданий может быть сколько угодно
(например, одна и та же папка на внешний диск и в облако). Задания выполняются по очереди.

Главное окно: слева список заданий с состоянием, справа выбранное задание на трёх вкладках —
«Обзор» (последний запуск, прогресс, запуск и остановка), «Настройки» (название, что
защищать, хранилище или папка зеркала и его политика, сколько снапшотов хранить, расписание) и «Восстановление» (снапшот целиком,
папка или отдельный файл, в новую папку). Значок ☁︎ в строке меню показывает состояние
заданий и процент, умеет запустить все задания, остановить и открыть окно.
Пароли и ключи хранятся в Связке ключей.

Задание можно запускать по расписанию: каждый день в заданное время или каждые N часов.
Расписание работает, пока iBindle запущен, поэтому включите «Открывать iBindle при входе
в систему» (⌘,). Запуск по расписанию ничего не спрашивает: если диск не подключён или нет
пароля, он записывается как ошибка (с уведомлением), а следующий пройдёт в своё время.

### Утилита `ibindle`

```sh
ibindle init     --repo /Volumes/Disk/backup
ibindle backup   --repo /Volumes/Disk/backup
ibindle snapshots --repo /Volumes/Disk/backup
ibindle restore  --repo /Volumes/Disk/backup ~/Restored --path "Документы/Отчёт.pdf"
ibindle mirror   --dest /Volumes/Flash/iCloud --deleted archive --archive-days 30
ibindle backup   --repo /Volumes/Disk/backup --keep-daily 30 --keep-monthly 12
```

Коды возврата: 0 — всё сохранено, 1 — ошибка, 2 — не выбрана политика зеркала,
3 — закончено, но часть файлов не удалось скачать, прочитать или скопировать.

Пароль бэкапа берётся из `IBINDLE_PASSWORD` или `--password-file`.

| Хранилище | `--repo` | Опции `-o` |
|---|---|---|
| Папка, внешний диск, SMB | `/Volumes/Disk/backup` | — |
| SFTP | `opendal:sftp` | `endpoint=host:22`, `user`, `key=~/.ssh/id_ed25519`, `root` |
| S3 и совместимые | `opendal:s3` | `bucket`, `region`, `endpoint`, `access_key_id`, `secret_access_key`, `root` |
| WebDAV | `opendal:webdav` | `endpoint`, `username`, `password`, `root` |
| restic rest-server | `rest:https://user:pass@host:8000/` | — |

### Сборка

```sh
sh make-app.sh
```

Нужен Rust 1.91 или новее и Command Line Tools. Получится `target/iBindle.app`
и `target/release/ibindle`. Полная сборка оптимизирует размер и занимает несколько минут;
чтобы быстро попробовать изменение — `FAST=1 sh make-app.sh`. Подписанный и нотаризованный релиз — см. [RELEASING.md](RELEASING.md).

**Подпись для разработки.** По умолчанию сборка подписывается «на лету» (ad-hoc), и после
каждой пересборки macOS заново спрашивает доступ к паролям в Связке ключей. Чтобы этого
не было, создайте один раз самоподписанный сертификат: «Связка ключей» → меню
«Связка ключей» → «Ассистент сертификации» → «Создать сертификат…», имя
`iBindle Dev`, тип удостоверения «Самоподписанный корневой», тип сертификата
«Подпись кода». Затем собирайте так:

```sh
SIGN_IDENTITY="iBindle Dev" sh make-app.sh
```

### Устройство

| Папка | Что это |
|---|---|
| `crates/core` | Библиотека: iCloud, бэкап (поверх `rustic_core`), зеркало, хранилища |
| `crates/cli` | Утилита `ibindle` |
| `crates/app` | Приложение: главное окно и значок в строке меню (`objc2-app-kit`) |
| `vendor/rustic_backend` | Копия `rustic_backend` без лишних облачных сервисов (см. DECISIONS.md) |
| `crates/core/tests` | Сквозные тесты на «фейковом iCloud», идут в CI на macOS и Linux |

Принятые решения и их причины — в [DECISIONS.md](DECISIONS.md).

### Статус

Ранняя версия. Проверено на реальном iCloud (скачивание, выгрузка, бэкап пачками, зеркало,
приложение) и на тестовом окружении (прерывания, `kill -9`, официальный restic
`check --read-data`, хранилища SFTP, REST, WebDAV и S3).
