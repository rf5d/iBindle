# Выпуск релиза

Чтобы приложение открывалось у пользователей двойным кликом и проходило проверку Gatekeeper
(и в Homebrew Cask), оно должно быть подписано сертификатом Developer ID и нотаризовано Apple.

## Один раз

1. **Apple Developer Program** ($99 в год), индивидуальный аккаунт.
2. **Сертификат Developer ID Application.** Xcode → Settings → Accounts → Manage Certificates → «+»
   → Developer ID Application. Или на developer.apple.com → Certificates.
   Имя сертификата выглядит так: `Developer ID Application: Имя Фамилия (TEAMID)`:
   ```sh
   security find-identity -v -p codesigning
   ```
3. **Пароль приложения** для нотаризации: appleid.apple.com → Вход и безопасность →
   Пароли приложений.
4. **Профиль notarytool** на своём Mac:
   ```sh
   xcrun notarytool store-credentials ibindle-notary \
     --apple-id you@example.com --team-id TEAMID --password xxxx-xxxx-xxxx-xxxx
   ```

## Релиз со своего Mac

```sh
export DEVELOPER_ID="Developer ID Application: Имя Фамилия (TEAMID)"
export NOTARY_PROFILE=ibindle-notary
sh release.sh
```

Результат в `target/dist/`: `iBindle-<версия>.dmg` (подписан, нотаризован, билет
«пришит»), `ibindle-cli-<версия>-macos-universal.zip` и `SHA256SUMS.txt`.
Сборка универсальная: Apple Silicon и Intel.

## Релиз через GitHub Actions

В репозитории → Settings → Secrets and variables → Actions добавить:

| Секрет | Что это |
|---|---|
| `MACOS_CERT_P12` | Сертификат Developer ID с ключом, экспортированный из «Связки ключей» в .p12, в base64: `base64 -i cert.p12 \| pbcopy` |
| `MACOS_CERT_PASSWORD` | Пароль, заданный при экспорте .p12 |
| `DEVELOPER_ID` | `Developer ID Application: Имя Фамилия (TEAMID)` |
| `APPLE_ID` | Apple ID разработчика |
| `APPLE_TEAM_ID` | TEAMID |
| `APPLE_APP_PASSWORD` | Пароль приложения из шага 3 |

Потом поднять версию в `Cargo.toml` (`[workspace.package] version`) и отправить тег:

```sh
git tag v0.3.0
git push origin v0.3.0
```

Workflow `release.yml` соберёт, подпишет, нотаризует и создаст черновик релиза с файлами.
Черновик нужно проверить и опубликовать вручную.

## Проверка

```sh
spctl --assess --type open --context context:primary-signature -v iBindle-*.dmg
codesign --verify --deep --strict -v "/Applications/iBindle.app"
```
