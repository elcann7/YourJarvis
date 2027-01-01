# YourJarvis (Novcept)

Windows üçün Rust əsaslı lokal AI masaüstü köməkçisi (overlay notch + Studio UI + UIA/vision/voice).

## Tələblər

- **Windows 10/11** (64-bit)
- **Rust** (stable, edition 2024): [rustup.rs](https://rustup.rs)
- **Visual Studio Build Tools** (`Desktop development with C++` + Windows 10/11 SDK — `rc.exe` ikona üçün)
- **Microsoft Edge WebView2 Runtime** (Windows 11-də standart gəlir; `wry` üçün lazımdır)

## Quraşdırma və işə salma

```powershell
git clone https://github.com/elcann7/YourJarvis.git
cd YourJarvis

# Release build
cargo build --release

# İşə salma
.\target\release\YourJarvis.exe
```

İnkişaf rejimində:

```powershell
cargo run --bin YourJarvis
```

## Konfiqurasiya

- Parametrlər və API açarları avtomatik `%LOCALAPPDATA%\YourJarvis\config.json` faylında saxlanılır (repo-ya daxil deyil).
- İlk açılışda **Studio** panelindən provayderinizi (BYOS, BYOK API və ya lokal Ollama) və lazım olan açarları daxil edə bilərsiniz.
- Standart qısayol: `Alt+Shift+J` (aç/bağla).

## Yoxlama

```powershell
cargo test --workspace
```
