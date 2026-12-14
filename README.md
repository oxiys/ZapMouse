<div align="center">

<img src="assets/banner.svg" alt="ZapMouse Banner" width="100%" />

<br />
<br />

[![Latest Release](https://img.shields.io/github/v/release/oxiys/ZapMouse?style=for-the-badge&color=10b981&label=Release)](https://github.com/oxiys/ZapMouse/releases/latest)
[![Platform](https://img.shields.io/badge/Windows-10%20%2F%2011-0ea5e9?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/oxiys/ZapMouse/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-Edition%202024-f97316?style=for-the-badge&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Transport](https://img.shields.io/badge/QUIC-mTLS%201.3-14b8a6?style=for-the-badge)](#architettura--sicurezza)
[![Downloads](https://img.shields.io/github/downloads/oxiys/ZapMouse/total?style=for-the-badge&color=6366f1&label=Downloads)](https://github.com/oxiys/ZapMouse/releases)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-475569?style=for-the-badge)](LICENSE)

<br />

**Condividi mouse, tastiera, appunti, file e controlli rapidi tra PC Windows sulla stessa LAN.**<br />
100% Win32 nativo · Zero dipendenze esterne · Singolo eseguibile da ~4,3 MB.

[Scarica per Windows](https://github.com/oxiys/ZapMouse/releases/latest) · [Configurazione rapida](#avvio-rapido-tra-2-pc) · [Architettura](#architettura--sicurezza) · [Compila da sorgente](#compilazione-da-sorgente)

</div>

---

## Perché ZapMouse?

I KVM software tradizionali su Windows soffrono spesso di doppio cursore, tasti incastrati, micro-scatti su mouse gaming ad alto polling rate, problemi di DPI misti o crash in standby. **ZapMouse** è progettato da zero solo per **Windows-to-Windows** in **Rust** usando esclusivamente API Win32 native (`windows`) e **QUIC** (`quinn` + `rustls`):

| Caratteristica | Implementazione in ZapMouse |
| :--- | :--- |
| **Fluidità 1000Hz+ nativa** | Cattura **Raw Input (`WM_INPUT`)**, timer OS a **1 ms** (`timeBeginPeriod(1)`), QUIC Datagrams senza head-of-line blocking (`initial_rtt = 2 ms`, finestra `256 KB`), pipeline zero-hop con `SendInput` diretto. |
| **Un solo cursore visibile** | In invio, `WH_MOUSE_LL` blocca al 100% eventi/hover/click locali e parcheggia il cursore nell'angolo estremo fuori schermo senza alterare i cursori di sistema (in caso di crash il cursore non sparisce mai). |
| **Zero loop & zero tasti incastrati** | Filtro rigoroso `LLMHF_INJECTED` / `LLKHF_INJECTED` + magic tag, state machine esplicita (`Local`/`Sending`/`Receiving`), `session_epoch` sui datagrammi, `PressedInputTracker` con rilascio automatico su `Leave`, disconnessione, watchdog **> 150 ms** e failsafe `Ctrl+Alt+Pause`. |
| **Multi-monitor & DPI diversi** | `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`, mappatura proporzionale dell'asse Y tra risoluzioni/scaling diversi, resistenza bordo configurabile e deadzone angoli per non cambiare PC cliccando la `X` di una finestra. |
| **Appunti condivisi bidirezionali** | Testo (`CF_UNICODETEXT`), **HTML**, **screenshot/immagini (`CF_DIB` ↔ PNG)** e **copia/incolla di file e cartelle (`CF_HDROP`)** con doppia protezione anti-loop (SHA-256 + sequence number Win32). |
| **Drag & Drop file bidirezionale** | Trascina file o cartelle oltre il bordo in **entrambe le direzioni** (Host ↔ Client): trasferimento streaming a bassa priorità su QUIC Stream 2+ (zero lag sul mouse) con verifica SHA-256 sul Desktop + appunti remoti. |
| **Modalità Gaming / Fullscreen** | Auto-blocco cursore su giochi fullscreen esclusivi (`D3D/Vulkan`), borderless senza cornice e FPS con `ClipCursor` (ignora le normali finestre massimizzate sul secondo monitor) + toggle istantaneo `ScrollLock`. |
| **Sicurezza mTLS & LAN Discovery** | Certificati Ed25519 self-signed verificati per fingerprint SHA-256, pairing una tantum con PIN a 6 cifre, auto-discovery UDP LAN e riconnessione istantanea dopo standby/risveglio. |
| **Fluent Tray Windows 11** | Menu pop-over nativo scuro con angoli arrotondati DWM, badge ping live in ms, selettori 1-click, controlli rapidi (Lock/Sleep sincronizzati, **Wake-on-LAN** con risoluzione MAC automatica via ARP) e avvio con Windows. |

---

## Avvio rapido tra 2 PC

### 1. Scarica l'eseguibile
Scarica `zapmouse.exe` (oppure `ZapMouse-windows-x86_64.zip`) dall'[ultima Release](https://github.com/oxiys/ZapMouse/releases/latest) e copialo su **entrambi** i PC Windows 10/11. Non richiede installazione né runtime aggiuntivi.

### 2. Apri le porte sul Windows Firewall (su entrambi i PC)
Apri **PowerShell come Amministratore** ed esegui:

```powershell
New-NetFirewallRule -DisplayName "ZapMouse QUIC (UDP 24800)" `
  -Direction Inbound -Protocol UDP -LocalPort 24800 -Profile Private -Action Allow

New-NetFirewallRule -DisplayName "ZapMouse LAN Discovery (UDP 24801)" `
  -Direction Inbound -Protocol UDP -LocalPort 24801 -Profile Private -Action Allow
```

> Assicurati che il profilo di rete della tua LAN/Wi-Fi sia impostato su **Privata** (in alternativa usa `-Profile Private,Public -RemoteAddress LocalSubnet`).

### 3. Abbina i due PC (una sola volta)
1. Avvia `zapmouse.exe` su **PC A** e **PC B** (comparirà l'icona **Z** nella System Tray).
2. Su **PC A**: clicca l'icona nella Tray → **Genera PIN (Host)** (appare un PIN a 6 cifre valido 120s).
3. Su **PC B**: clicca l'icona nella Tray → **Inserisci PIN...**, digita il PIN (lascia vuoto l'IP per auto-discovery LAN, oppure inserisci `IP_PC_A:24800`) e conferma.
4. Scegli la **Posizione peer** dalla Tray (es. `Destra` su PC A e `Sinistra` su PC B). Configurazione e certificati vengono salvati in `%APPDATA%\ZapMouse\`.

---

## Scorciatoie da tastiera

Personalizzabili in `%APPDATA%\ZapMouse\config.toml`:

| Hotkey | Azione |
| :--- | :--- |
| `Ctrl + Alt + Pause` | **Failsafe di emergenza** — rilascia subito tutti i tasti/pulsanti e riprende il controllo locale |
| `Ctrl + Alt + 1` | Passa istantaneamente al PC locale |
| `Ctrl + Alt + 2` | Passa istantaneamente al peer remoto |
| `ScrollLock` / `Ctrl + Alt + L` | Blocca / sblocca il cursore sul PC corrente (Modalità Gaming) |

---

## Architettura & Sicurezza

```mermaid
flowchart LR
    subgraph W32["Thread Win32 (HIGHEST + Timer 1ms)"]
        RAW["WM_INPUT (Raw Mouse 1000Hz+)"]
        HOOK["WH_MOUSE_LL + WH_KEYBOARD_LL"]
        OLE["OLE IDropTarget Edge Strip\n+ WM_CLIPBOARDUPDATE"]
        UI["Fluent Dark Tray Popover (DWM)"]
    end

    subgraph CORE["Runtime Tokio + KvmStateMachine"]
        SM["State Machine\n(Local / Sending / Receiving)\n+ Watchdog 30ms / 150ms"]
        INJ["SendInput / SetCursorPos diretto"]
    end

    subgraph NET["Trasporto QUIC + mTLS 1.3 (quinn)"]
        DG["QUIC Datagrams (Zero-HOL)\nMouseMoveDelta + Ping/Pong"]
        S0["Stream 0 (Prio +100)\nTastiera / Click / Control"]
        S1["Stream 1 (Prio 0)\nAppunti (Testo/HTML/PNG)"]
        S2["Stream 2+ (Prio -100)\nStreaming File/Cartelle SHA-256"]
    end

    W32 -->|lock-free try_send| SM
    SM <--> NET
    SM --> INJ
```

### Struttura del Workspace Cargo
- [`crates/protocol`](crates/protocol) — Wire protocol compatto `postcard`, geometria multi-monitor DPI-agnostic, proof SHA-256 del pairing PIN.
- [`crates/core`](crates/core) — State machine KVM (`Local`/`Sending`/`Receiving`), `PressedInputTracker`, logica bordo/angoli, config TOML.
- [`crates/input-win32`](crates/input-win32) — Hook Win32, `WM_INPUT`, `SendInput` con scancode estesi `E0`/`E1`/`AltGr`, rilevamento fullscreen, `IDropTarget` OLE, Fluent Tray Popover e autostart Registry.
- [`crates/net`](crates/net) — QUIC (`quinn`), certificati Ed25519 + mTLS, `FastDatagramTx`, streaming file/appunti, UDP LAN discovery e Wake-on-LAN.
- [`crates/clipboard`](crates/clipboard) — Bridge Win32 clipboard (`CF_UNICODETEXT`, `HTML Format`, `CF_DIB` ↔ PNG, `CF_HDROP`) + anti-loop guard.
- [`crates/transfer`](crates/transfer) — Pianificazione ricorsiva file/cartelle, sanitizzazione anti path-traversal e gestione collisioni Desktop.
- [`crates/app`](crates/app) — Eseguibile singolo `zapmouse.exe`.

---

## Compilazione da sorgente

Requisiti: **Rust 1.88+** (Edition 2024) su Windows 10/11 con Visual Studio Build Tools C++ (**MSVC**) oppure MinGW-w64 (**GNU**).

```powershell
# Esegui tutti i test (unit + integrazione QUIC mTLS / clipboard / file transfer)
cargo test --workspace

# Compila il singolo eseguibile release ottimizzato (LTO + strip, senza console)
cargo build --release -p zapmouse
# Output: target\release\zapmouse.exe
```

*(Con toolchain GNU/MinGW usa `cargo +stable-x86_64-pc-windows-gnu build --release -p zapmouse`.)*

---

## Roadmap

- [x] **Fase 1 — Core KVM Rock-Solid**: Raw Input 1000Hz+, QUIC mTLS + PIN pairing, LAN discovery, zero doppio cursore, scancode estesi + ISO/AltGr, watchdog 150 ms, failsafe, System Tray nativa.
- [x] **Fase 2 — Produttività Avanzata**: Clipboard bidirezionale completa (testo, HTML, screenshot `CF_DIB`/PNG, file `CF_HDROP`), Drag & Drop bidirezionale oltre il bordo, auto-blocco Gaming/Fullscreen, Lock/Sleep sincronizzati, Wake-on-LAN automatico, Fluent Dark Tray Popover, pipeline cursore zero-hop a 1 ms.
- [ ] **Fase 3 — Esperienza Utente & Permessi Elevati**: Editor visuale multi-monitor drag & drop (`egui` on-demand) e modalità Windows Service / `uiAccess` per controllare anche UAC, Gestione Attività e schermata di blocco.

---

## Licenza

Distribuito sotto doppia licenza **MIT** o **Apache-2.0**. Vedi [LICENSE](LICENSE).
