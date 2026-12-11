# PEC Exporter

Strumento da riga di comando (interfaccia interattiva in italiano) per **analizzare una casella PEC/email, esportare i messaggi in file `.eml` (allegati inclusi) e, opzionalmente, cancellarli dal server dopo l'esportazione**. Le esportazioni vengono indicizzate in un database SQLite locale con hash SHA-256 dei file.

> **Progetto personale.** Questo software è stato sviluppato e pubblicato a **uso personale e sperimentale**. Non è un prodotto aziendale, non offre alcuna garanzia e **va utilizzato a proprio rischio e sotto la propria responsabilità**. Non distribuirlo né utilizzarlo in contesti professionali senza una verifica preventiva.

## Ambiente di sviluppo

- **Linguaggio:** Rust (edition 2024), toolchain `cargo`/`rustc` standard.
- **IDE:** Visual Studio Code.
- **Sistema operativo di destinazione:** Windows (il `build.rs` incorpora icona e metadati `.exe` tramite `winres`; il codice usa `windows-sys` per la console). La logica IMAP è comunque platform-independent.
- **Dipendenze:** solo crate pubbliche da crates.io (vedi `Cargo.toml` / `Cargo.lock`): `imap`, `native-tls`, `mailparse`, `rusqlite`, `tokio`, `dialoguer`, `console`, ecc.
- **Build:** `cargo build --release` → binario in `target/release/pec_exporter.exe`.

## Uso di intelligenza artificiale

Il codice è stato sviluppato con il **supporto di un assistente AI (Google Gemini)**: parti della stesura e del refactoring sono state generate/assistite dall'AI, poi **riviste, corrette e testate dall'autore**. Non ci sono "firme" dell'AI nel codice stesso; questa sezione è la dichiarazione di uso.

Mistral Vibe è stato utilizzato per il solo push su Github.

## Compatibilità: qualsiasi fornitore, non solo PosteCert

Il tool **funziona con qualsiasi fornitore PEC e, in generale, con qualsiasi casella email che supporti IMAP su TLS** — non solo PosteCert. Nel codice non c'è nulla vincolato a un gestore specifico: scegliendo **"Inserisci una nuova casella"** il programma chiede **server IMAP, porta e indirizzo email** e usa comandi IMAP standard.

Requisiti tecnici legati a come è scritto attualmente:

- **IMAPS (TLS diretto, porta 993):** il client apre subito una connessione cifrata TLS. Tutti i principali gestori PEC italiani (Aruba, InfoCert/Legalmail, Namirial, Register, PosteCert) usano questo standard sulla porta 993. **Non** supporta connessioni in chiaro né STARTTLS sulla porta 143.
- **Estensione `UIDPLUS` per la cancellazione:** analisi ed esportazione funzionano su qualsiasi server IMAP, ma la **cancellazione mirata post-esportazione** richiede che il provider annunci `UIDPLUS` (necessario per usare `UID EXPUNGE` in sicurezza). Se un gestore non la supporta, l'esportazione va a buon fine e viene bloccata solo la rimozione dal server.
- **Gestione della quota:** la correzione per l'anomalia `QUOTA` di PosteCert interviene solo in caso di errore; se un altro fornitore restituisce una risposta `QUOTA` standard, il programma la legge e la mostra correttamente.

## Cosa fa

1. **Analisi della casella:** connessione TLS, elenco cartelle, statistiche (numero messaggi, date, quota, capability del server).
2. **Esportazione:** scelta di cartella e periodo (data inizio/fine), salvataggio dei messaggi come file `.eml` completi (allegati inclusi), nominati `YYYYMMDD-OGGETTO-ID.eml`, con indice SQLite (`uid`, percorso, SHA-256) per verifica e deduplicazione.
3. **Cancellazione post-esportazione (opzionale):** rimozione mirata dal server dei soli messaggi esportati, tramite `UID EXPUNGE` (richiede `UIDPLUS`).

Le credenziali non vengono mai salvate: la password è richiesta a ogni sessione. Le impostazioni (server/porta/caselle configurate) sono salvate in locale in `settings.sqlite3` sotto la cartella di configurazione dell'utente (`%APPDATA%\pec_exporter` su Windows). Un log diagnostico (`pec_exporter.log`) viene scritto accanto all'eseguibile.

## File esclusi dal repository

Per non esporre dati personali o di lavoro, nel repository **non** vengono caricati: file di log (`*.log`, che possono contenere indirizzi email reali, percorsi di rete e oggetti delle email), database (`*.sqlite3`), eseguibili (`*.exe`), scorciatoie Windows (`*.lnk`) e la cartella di build (`/target`). Vedi `.gitignore`.

## Licenza e responsabilità

Progetto personale pubblicato "as is", senza alcuna garanzia. L'uso è a carico e rischio dell'utilizzatore.
