use anyhow::{Context, Result};
use chrono::{Days, NaiveDate};
use console::{Term, style};
use dialoguer::{Confirm, Input, Select, theme::ColorfulTheme};
use imap::Session;
use mailparse::parse_mail;
use native_tls::TlsConnector;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;
use unicode_segmentation::UnicodeSegmentation;

struct ExportConfig {
    imap_server: String,
    imap_port: u16,
    email: String,
    password: String,
    export_dir: String,
    mailbox: String,
    search_query: String,
}

struct DeleteConfig {
    imap_server: String,
    imap_port: u16,
    email: String,
    password: String,
}

struct ExportedMessage {
    uid: u32,
    size: u64,
    path: PathBuf,
    sha256: String,
}

struct ExportReceipt {
    mailbox: String,
    uid_validity: Option<u32>,
    messages: Vec<ExportedMessage>,
}

fn exported_uid_set(messages: &[ExportedMessage]) -> String {
    messages
        .iter()
        .map(|message| message.uid.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("File EML esportato non trovato: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

struct CheckConfig {
    imap_server: String,
    imap_port: u16,
    email: String,
    password: String,
}

#[derive(Clone)]
struct FolderSummary {
    name: String,
    messages: u32,
    unseen: Option<u32>,
    total_size: u64,
    oldest: Option<String>,
    newest: Option<String>,
    size_complete: bool,
    dates_complete: bool,
    selectable: bool,
}

struct MailboxReport {
    folders: Vec<FolderSummary>,
    capabilities: Vec<String>,
    quota: String,
}

#[derive(Clone, PartialEq, Eq)]
struct SavedAccount {
    imap_server: String,
    imap_port: u16,
    email: String,
}

enum ExportEvent {
    Log(String),
    CheckFinished(Result<MailboxReport, String>),
    Finished(Result<ExportReceipt, String>),
    DeleteFinished(Result<usize, String>),
}

struct AppState {
    imap_server: String,
    imap_port: String,
    saved_accounts: Vec<SavedAccount>,
    settings_path: PathBuf,
}

impl AppState {
    fn load() -> Result<Self> {
        let settings_path = settings_path()?;
        if let Some(parent) = settings_path.parent() {
            fs::create_dir_all(parent)
                .context("Impossibile creare la cartella delle impostazioni")?;
        }
        let connection = Connection::open(&settings_path)
            .context("Impossibile aprire il database delle impostazioni")?;
        initialize_settings_database(&connection)?;

        let saved_accounts = load_saved_accounts(&connection)?;

        let imap_server = get_setting(&connection, "imap_server")?.unwrap_or_default();
        let imap_port = get_setting(&connection, "imap_port")?.unwrap_or_else(|| "993".to_string());

        Ok(Self {
            imap_server,
            imap_port,
            saved_accounts,
            settings_path,
        })
    }

    fn save_account(&mut self, account: &SavedAccount) -> Result<()> {
        let mut connection = Connection::open(&self.settings_path)
            .context("Impossibile aprire il database delle impostazioni")?;
        store_saved_account(&mut connection, account)?;
        self.saved_accounts = load_saved_accounts(&connection)?;
        self.imap_server = account.imap_server.clone();
        self.imap_port = account.imap_port.to_string();
        Ok(())
    }
}

fn initialize_settings_database(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS saved_accounts (
            id INTEGER PRIMARY KEY,
            imap_server TEXT NOT NULL,
            imap_port INTEGER NOT NULL,
            email TEXT NOT NULL,
            UNIQUE (imap_server, imap_port, email)
        );
        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;
    Ok(())
}

fn store_saved_account(connection: &mut Connection, account: &SavedAccount) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute(
        "INSERT INTO saved_accounts (imap_server, imap_port, email)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (imap_server, imap_port, email) DO NOTHING",
        params![account.imap_server, account.imap_port, account.email],
    )?;
    transaction.execute(
        "INSERT INTO settings (key, value) VALUES ('imap_server', ?1)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [&account.imap_server],
    )?;
    transaction.execute(
        "INSERT INTO settings (key, value) VALUES ('imap_port', ?1)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [account.imap_port.to_string()],
    )?;
    transaction.commit()?;
    Ok(())
}

fn settings_path() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    }
    .context("Impossibile determinare la cartella delle impostazioni utente")?;
    Ok(base.join("pec_exporter").join("settings.sqlite3"))
}

fn diagnostic_log_path() -> Result<PathBuf> {
    let executable =
        std::env::current_exe().context("Impossibile determinare il percorso dell'eseguibile")?;
    let directory = executable
        .parent()
        .context("Impossibile determinare la cartella dell'eseguibile")?;
    Ok(directory.join("pec_exporter.log"))
}

fn open_diagnostic_log() -> Result<(PathBuf, File)> {
    let path = diagnostic_log_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("Impossibile creare la cartella dei log")?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("Impossibile aprire il log {}", path.display()))?;
    Ok((path, file))
}

fn write_log(file: &mut File, message: &str) -> Result<()> {
    writeln!(
        file,
        "{} {}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %:z"),
        message
    )
    .context("Impossibile scrivere il log diagnostico")?;
    file.flush()
        .context("Impossibile salvare il log diagnostico")
}

fn decode_password_input(input: &[u16]) -> Result<String> {
    if !input
        .iter()
        .any(|character| matches!(character, 0x0a | 0x0d))
    {
        anyhow::bail!("Password troppo lunga per il prompt della console");
    }
    let password = String::from_utf16_lossy(input)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if password.is_empty() {
        anyhow::bail!("La password non può essere vuota");
    }
    Ok(password)
}

#[cfg(windows)]
fn prompt_password() -> Result<String> {
    use std::io;
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, ReadConsoleW, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    struct RestoreConsoleMode {
        handle: windows_sys::Win32::Foundation::HANDLE,
        mode: u32,
    }

    impl Drop for RestoreConsoleMode {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.handle, self.mode);
            }
        }
    }

    eprint!("Password (non viene salvata): ");
    io::stderr().flush()?;

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle as isize == -1 {
        anyhow::bail!("Impossibile accedere all'input della console");
    }
    let mut original_mode = 0_u32;
    if unsafe { GetConsoleMode(handle, &mut original_mode) } == 0 {
        return Err(io::Error::last_os_error())
            .context("Impossibile leggere la modalità della console");
    }
    if unsafe { SetConsoleMode(handle, original_mode & !ENABLE_ECHO_INPUT) } == 0 {
        return Err(io::Error::last_os_error())
            .context("Impossibile nascondere la password nella console");
    }
    let _restore_mode = RestoreConsoleMode {
        handle,
        mode: original_mode,
    };

    let mut buffer = vec![0_u16; 32_768];
    let mut chars_read = 0_u32;
    if unsafe {
        ReadConsoleW(
            handle,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut chars_read,
            std::ptr::null(),
        )
    } == 0
    {
        eprintln!();
        return Err(io::Error::last_os_error()).context("Impossibile leggere la password");
    }
    eprintln!();

    decode_password_input(&buffer[..chars_read as usize])
}

#[cfg(not(windows))]
fn prompt_password() -> Result<String> {
    dialoguer::Password::with_theme(&ColorfulTheme::default())
        .with_prompt("Password (non viene salvata)")
        .interact()
        .context("Impossibile leggere la password dal terminale")
}

fn get_setting(connection: &Connection, key: &str) -> Result<Option<String>> {
    Ok(connection
        .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?)
}

fn load_saved_accounts(connection: &Connection) -> Result<Vec<SavedAccount>> {
    let mut statement = connection
        .prepare("SELECT imap_server, imap_port, email FROM saved_accounts ORDER BY id DESC")?;
    let accounts = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .map(|row| {
            let (imap_server, imap_port, email) = row?;
            let imap_port = u16::try_from(imap_port)
                .context("Porta IMAP non valida nel database delle impostazioni")?;
            Ok(SavedAccount {
                imap_server,
                imap_port,
                email,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(accounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_accounts_persist_without_duplicates_and_update_server_settings() {
        let mut connection = Connection::open_in_memory().unwrap();
        initialize_settings_database(&connection).unwrap();
        let first = SavedAccount {
            imap_server: "imap.example.test".to_string(),
            imap_port: 993,
            email: "first@example.test".to_string(),
        };
        let second = SavedAccount {
            imap_server: "imap.example.test".to_string(),
            imap_port: 143,
            email: "second@example.test".to_string(),
        };

        store_saved_account(&mut connection, &first).unwrap();
        store_saved_account(&mut connection, &second).unwrap();
        store_saved_account(&mut connection, &first).unwrap();

        let accounts = load_saved_accounts(&connection).unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].email, second.email);
        assert_eq!(accounts[0].imap_port, second.imap_port);
        assert_eq!(accounts[1].email, first.email);
        assert_eq!(
            get_setting(&connection, "imap_server").unwrap().as_deref(),
            Some("imap.example.test")
        );
        assert_eq!(
            get_setting(&connection, "imap_port").unwrap().as_deref(),
            Some("993")
        );
    }

    #[test]
    fn folder_detail_marks_incomplete_server_metadata() {
        let folder = FolderSummary {
            name: "INBOX".to_string(),
            messages: 3,
            unseen: Some(1),
            total_size: 1024,
            oldest: Some("2022-01-01".to_string()),
            newest: Some("2022-03-01".to_string()),
            size_complete: false,
            dates_complete: false,
            selectable: true,
        };

        let detail = folder_detail(&folder);
        assert!(detail.contains("3 messaggi"));
        assert!(detail.contains("1 non letti"));
        assert!(detail.contains("~1.0 KB"));
        assert!(detail.contains("2022-01-01 — 2022-03-01"));
        assert!(detail.contains("dimensioni parziali"));
        assert!(detail.contains("date parziali"));
    }

    #[test]
    fn imap_mailbox_quoting_escapes_special_characters_and_rejects_newlines() {
        assert_eq!(
            quote_imap_string("PEC \"archivio\"\\2025").unwrap(),
            "\"PEC \\\"archivio\\\"\\\\2025\""
        );
        assert!(quote_imap_string("INBOX\r\nLOGOUT").is_err());
    }

    #[test]
    fn password_input_removes_only_terminal_line_endings() {
        assert_eq!(
            decode_password_input(&" p a ss \r\n".encode_utf16().collect::<Vec<_>>()).unwrap(),
            " p a ss "
        );
        assert!(decode_password_input(&[]).is_err());
    }

    #[test]
    fn imap_date_period_includes_both_selected_dates() {
        let (start, end, query) = imap_date_period("2025-03-24", "2025-03-24").unwrap();
        assert_eq!(start, NaiveDate::from_ymd_opt(2025, 3, 24).unwrap());
        assert_eq!(end, start);
        assert_eq!(query, "SINCE 24-Mar-2025 BEFORE 25-Mar-2025");
    }

    #[test]
    fn imap_date_period_rejects_invalid_or_reversed_dates() {
        assert!(imap_date_period("2025-02-30", "2025-03-01").is_err());
        assert!(imap_date_period("2025-03-02", "2025-03-01").is_err());
    }

    #[test]
    fn exported_uid_set_contains_only_exported_message_uids() {
        let messages = [
            ExportedMessage {
                uid: 16,
                size: 100,
                path: PathBuf::from("first.eml"),
                sha256: "first".to_string(),
            },
            ExportedMessage {
                uid: 42,
                size: 250,
                path: PathBuf::from("second.eml"),
                sha256: "second".to_string(),
            },
        ];
        assert_eq!(exported_uid_set(&messages), "16,42");
        assert!(exported_uid_set(&[]).is_empty());
    }
}

fn connect_imap(
    imap_server: &str,
    imap_port: u16,
    email: &str,
    password: &str,
) -> Result<Session<native_tls::TlsStream<std::net::TcpStream>>> {
    let tls = TlsConnector::builder().build()?;
    let client = imap::connect((imap_server, imap_port), imap_server, &tls)
        .context("Impossibile connettersi al server IMAP")?;

    let session = client
        .login(email, password)
        .map_err(|e| anyhow::anyhow!("Errore di autenticazione: {}", e.0))?;

    Ok(session)
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

fn print_banner(log_path: &Path) {
    let width = Term::stdout().size().1.clamp(56, 78) as usize;
    let inner_width = width - 2;
    let title = "PEC EXPORTER";
    let subtitle = "Analisi IMAP  |  Esportazione EML verificata";
    let title_padding = inner_width.saturating_sub(title.len() + 2);
    let subtitle_padding = inner_width.saturating_sub(subtitle.len() + 2);
    println!();
    println!("{}", style(format!("╭{}╮", "─".repeat(inner_width))).cyan());
    println!(
        "{}",
        style(format!(
            "│  {}{}│",
            style(title).bold().white(),
            " ".repeat(title_padding)
        ))
        .cyan()
    );
    println!(
        "{}",
        style(format!(
            "│  {}{}│",
            style(subtitle).dim(),
            " ".repeat(subtitle_padding)
        ))
        .cyan()
    );
    println!("{}", style(format!("╰{}╯", "─".repeat(inner_width))).cyan());
    println!(
        "{} {}",
        style("LOG").bold().yellow(),
        style(log_path.display()).dim()
    );
    println!();
}

fn print_section(title: &str) {
    println!(
        "\n{}",
        style(format!("━━  {title}  ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"))
            .cyan()
            .bold()
    );
}

fn print_progress(message: &str) {
    let label = if message.contains("ERRORE") {
        style("✖").red().bold()
    } else if message.contains("Avviso") || message.contains("non disponibile") {
        style("!").yellow().bold()
    } else if message.contains("riuscito")
        || message.contains("completata")
        || message.contains("completato")
        || message.contains("Salvato:")
    {
        style("✔").green().bold()
    } else {
        style("›").cyan().bold()
    };
    println!("  {label} {}", style(message).dim());
}

fn print_folder_report(folders: &[&FolderSummary]) {
    for (index, folder) in folders.iter().enumerate() {
        println!(
            "  {} {}",
            style(format!("{:>2}", index + 1)).dim(),
            style(&folder.name).bold().cyan()
        );
        println!("     {}", style(folder_detail(folder)).white());
    }
}

fn quote_imap_string(value: &str) -> Result<String> {
    if value.contains(['\r', '\n', '\0']) {
        anyhow::bail!("Il nome della cartella contiene caratteri non validi");
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn imap_date_period(start: &str, end: &str) -> Result<(NaiveDate, NaiveDate, String)> {
    let start = NaiveDate::parse_from_str(start, "%Y-%m-%d")
        .context("La data iniziale deve essere nel formato AAAA-MM-GG")?;
    let end = NaiveDate::parse_from_str(end, "%Y-%m-%d")
        .context("La data finale deve essere nel formato AAAA-MM-GG")?;
    if end < start {
        anyhow::bail!("La data finale non può precedere la data iniziale");
    }
    let exclusive_end = end
        .checked_add_days(Days::new(1))
        .context("La data finale è fuori dall'intervallo supportato")?;
    let query = format!(
        "SINCE {} BEFORE {}",
        start.format("%d-%b-%Y"),
        exclusive_end.format("%d-%b-%Y")
    );
    Ok((start, end, query))
}

fn fetch_folder_summary(
    imap_session: &mut Session<native_tls::TlsStream<std::net::TcpStream>>,
    mailbox: &str,
    events: &Sender<ExportEvent>,
    folder_index: usize,
    folder_count: usize,
) -> Result<FolderSummary> {
    let _ = events.send(ExportEvent::Log(format!(
        "Analisi cartella {folder_index}/{folder_count}: {mailbox}"
    )));
    let _ = events.send(ExportEvent::Log(format!(
        "Invio EXAMINE per la cartella {mailbox}"
    )));
    let selected = imap_session
        .examine(mailbox)
        .with_context(|| format!("EXAMINE non riuscito per la cartella {mailbox}"))?;
    let _ = events.send(ExportEvent::Log(format!(
        "EXAMINE riuscito per {mailbox}: {} messaggi, {} non letti",
        selected.exists,
        selected
            .unseen
            .map_or_else(|| "n.d.".to_string(), |count| count.to_string())
    )));
    let _ = events.send(ExportEvent::Log(format!(
        "Invio UID SEARCH ALL per la cartella {mailbox}"
    )));
    let mut uids = match imap_session.uid_search("ALL") {
        Ok(uids) => {
            let uids = uids.into_iter().collect::<Vec<_>>();
            let _ = events.send(ExportEvent::Log(format!(
                "UID SEARCH riuscito per {mailbox}: {} UID",
                uids.len()
            )));
            uids
        }
        Err(error) => {
            let message = format!(
                "Ricerca UID non riuscita in {mailbox}: {error}. Conteggio e non letti provengono da EXAMINE; dimensioni e date non disponibili."
            );
            let _ = events.send(ExportEvent::Log(message));
            return Ok(FolderSummary {
                name: mailbox.to_string(),
                messages: selected.exists,
                unseen: selected.unseen,
                total_size: 0,
                oldest: None,
                newest: None,
                size_complete: false,
                dates_complete: false,
                selectable: true,
            });
        }
    };
    uids.sort_unstable();
    let messages = selected.exists;
    let mut total_size = 0_u64;
    let mut oldest = None;
    let mut newest = None;
    let mut metadata_count = 0_usize;
    let mut size_complete = true;
    let mut dates_complete = true;

    for batch in uids.chunks(200) {
        let uid_set = batch
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let _ = events.send(ExportEvent::Log(format!(
            "Invio UID FETCH metadati per {mailbox}: batch {} ({} UID)",
            metadata_count / 200 + 1,
            batch.len()
        )));
        let fetched = match imap_session.uid_fetch(uid_set, "(UID INTERNALDATE RFC822.SIZE)") {
            Ok(fetched) => {
                let _ = events.send(ExportEvent::Log(format!(
                    "UID FETCH metadati riuscito per {mailbox}: {} risposte",
                    fetched.len()
                )));
                fetched
            }
            Err(error) => {
                let message = format!(
                    "Lettura dei metadati interrotta in {mailbox}: {error}. Il report della cartella è parziale."
                );
                let _ = events.send(ExportEvent::Log(message));
                size_complete = false;
                dates_complete = false;
                break;
            }
        };
        for message in fetched.iter() {
            if message.uid.is_none() {
                continue;
            }
            metadata_count += 1;
            if let Some(size) = message.size {
                total_size += u64::from(size);
            } else {
                size_complete = false;
            }
            if let Some(date) = message.internal_date() {
                let date = date.format("%Y-%m-%d").to_string();
                if oldest.as_ref().is_none_or(|current| date < *current) {
                    oldest = Some(date.clone());
                }
                if newest.as_ref().is_none_or(|current| date > *current) {
                    newest = Some(date);
                }
            } else {
                dates_complete = false;
            }
        }
    }

    if usize::try_from(selected.exists).unwrap_or(usize::MAX) != uids.len()
        || metadata_count != uids.len()
    {
        size_complete = false;
        dates_complete = false;
    }
    Ok(FolderSummary {
        name: mailbox.to_string(),
        messages,
        unseen: selected.unseen,
        total_size,
        oldest,
        newest,
        size_complete,
        dates_complete,
        selectable: true,
    })
}

fn get_quota(
    imap_session: &mut Session<native_tls::TlsStream<std::net::TcpStream>>,
    mailbox: &str,
) -> String {
    let quoted_mailbox = match quote_imap_string(mailbox) {
        Ok(value) => value,
        Err(error) => return format!("Quota non leggibile: {error}"),
    };
    
    match imap_session.run_command_and_read_response(format!("GETQUOTAROOT {quoted_mailbox}")) {
        Ok(response) => {
            let response = String::from_utf8_lossy(&response);
            let storage = Regex::new(r"(?i)STORAGE\s+(\d+)\s+(\d+)");
            if let Ok(storage) = storage
                && let Some(captures) = storage.captures(&response)
            {
                let used_kb = captures[1].parse::<u64>().ok();
                let limit_kb = captures[2].parse::<u64>().ok();
                if let (Some(used_kb), Some(limit_kb)) = (used_kb, limit_kb) {
                    return format!(
                        "{} utilizzati su {}",
                        format_size(used_kb.saturating_mul(1024)),
                        if limit_kb == 0 {
                            "illimitata".to_string()
                        } else {
                            format_size(limit_kb.saturating_mul(1024))
                        }
                    );
                }
            }
            "Il server annuncia QUOTA ma non fornisce dati validi.".to_string()
        }
        Err(error) => {
            let err_str = error.to_string();
            // Intercetta l'errore specifico di PosteCert senza considerarlo critico
            if err_str.contains("Unable to parse status response") {
                "Non supportata correttamente dal provider".to_string()
            } else {
                format!("Non disponibile ({})", err_str)
            }
        }
    }
}

fn run_check(config: &CheckConfig, events: &Sender<ExportEvent>) -> Result<MailboxReport> {
    let _ = events.send(ExportEvent::Log(format!(
        "Connessione TLS e autenticazione su {}:{}...",
        config.imap_server, config.imap_port
    )));
    let mut imap_session = connect_imap(
        &config.imap_server,
        config.imap_port,
        &config.email,
        &config.password,
    )?;
    let capabilities = imap_session.capabilities()?;
    let capability_names = capabilities
        .iter()
        .map(|capability| format!("{capability:?}"))
        .collect::<Vec<_>>();
    let quota_supported = capabilities.has_str("QUOTA");

    let _ = events.send(ExportEvent::Log(
        "Accesso riuscito. Rilevamento cartelle e statistiche...".to_string(),
    ));
    let names = imap_session.list(None, Some("*"))?;
    let mut folders = Vec::with_capacity(names.len());
    let selectable_names = names
        .iter()
        .filter(|name| {
            !name
                .attributes()
                .iter()
                .any(|attribute| matches!(attribute, imap::types::NameAttribute::NoSelect))
        })
        .map(|name| name.name().to_string())
        .collect::<Vec<_>>();
    let folder_count = selectable_names.len();

    for name in names.iter() {
        let mailbox = name.name().to_string();
        let selectable = !name
            .attributes()
            .iter()
            .any(|attribute| matches!(attribute, imap::types::NameAttribute::NoSelect));
        if !selectable {
            folders.push(FolderSummary {
                name: mailbox,
                messages: 0,
                unseen: None,
                total_size: 0,
                oldest: None,
                newest: None,
                size_complete: false,
                dates_complete: false,
                selectable: false,
            });
            continue;
        }

        let folder_index = folders.iter().filter(|folder| folder.selectable).count() + 1;
        let summary = fetch_folder_summary(
            &mut imap_session,
            &mailbox,
            events,
            folder_index,
            folder_count,
        )?;
        folders.push(summary);
    }

    let quota = if quota_supported {
        let _ = events.send(ExportEvent::Log(
            "Il server annuncia QUOTA: avvio interrogazione quota".to_string(),
        ));
        let quota_mailbox = selectable_names
            .iter()
            .find(|name| name.eq_ignore_ascii_case("INBOX"))
            .or_else(|| selectable_names.first());
        match quota_mailbox {
            Some(mailbox) => get_quota(&mut imap_session, mailbox),
            None => "Quota non interrogata: nessuna cartella selezionabile.".to_string(),
        }
    } else {
        "Il server non annuncia il supporto QUOTA.".to_string()
    };
    let _ = events.send(ExportEvent::Log(format!("Esito quota: {quota}")));

    let _ = events.send(ExportEvent::Log("Chiusura sessione IMAP".to_string()));
    match imap_session.logout() {
        Ok(()) => {
            let _ = events.send(ExportEvent::Log("Sessione IMAP chiusa".to_string()));
        }
        Err(error) => {
            let err_str = error.to_string();
            if err_str.contains("Unable to parse status response") {
                // Silenzia l'avviso se è la conseguenza del bug QUOTA del server
                let _ = events.send(ExportEvent::Log(
                    "Sessione IMAP chiusa (disconnessione forzata lato server)".to_string()
                ));
            } else {
                let _ = events.send(ExportEvent::Log(format!(
                    "Avviso: il server non ha completato LOGOUT correttamente ({err_str}); report della casella comunque completato."
                )));
            }
        }
    }
    
    Ok(MailboxReport {
        folders,
        capabilities: capability_names,
        quota,
    })
}

fn sanitize_filename(date_str: &str, subject: &str, uid_hash: &str) -> String {
    // 1. Rimuove caratteri illegali per Windows
    let re = Regex::new(r"[<>:/\\|?*\x00-\x1F]").unwrap();
    let safe_subject = re.replace_all(subject, "_").into_owned();
    
    // 2. Tronca l'oggetto (fino a 60 caratteri)
    let truncated_subject: String = safe_subject.graphemes(true).take(60).collect();
    
    // 3. Usa i primi 8 caratteri dell'hash o dell'ID univoco
    let short_hash = &uid_hash[0..8];
    
    // Formato finale: YYYYMMDD-OGGETTO-ID.eml
    format!("{}-{}-{}.eml", date_str, truncated_subject, short_hash)
}

fn run_export(config: &ExportConfig, events: &Sender<ExportEvent>) -> Result<ExportReceipt> {
    fs::create_dir_all(&config.export_dir)
        .context("Impossibile creare la directory di destinazione")?;

    let _ = events.send(ExportEvent::Log(format!(
        "Connessione al server IMAP {}...",
        config.imap_server
    )));
    let mut imap_session = connect_imap(
        &config.imap_server,
        config.imap_port,
        &config.email,
        &config.password,
    )?;

    let _ = events.send(ExportEvent::Log(format!(
        "Selezione cartella {}...",
        config.mailbox
    )));
    let selected_mailbox = imap_session.select(&config.mailbox)?;

    let _ = events.send(ExportEvent::Log(format!(
        "Ricerca messaggi con criterio: {}",
        config.search_query
    )));
    let messages = imap_session.uid_search(&config.search_query)?;
    let _ = events.send(ExportEvent::Log(format!(
        "Trovati {} messaggi.",
        messages.len()
    )));

    let mut message_uids: Vec<_> = messages.into_iter().collect();
    message_uids.sort_unstable();
    let message_count = message_uids.len();
    let mut exported = Vec::with_capacity(message_count);

    for (index, uid) in message_uids.into_iter().enumerate() {
        let _ = events.send(ExportEvent::Log(format!(
            " Elaborazione messaggio {}/{} (UID: {})",
            index + 1,
            message_count,
            uid
        )));

        let fetch_result = imap_session.uid_fetch(uid.to_string(), "(UID INTERNALDATE RFC822.SIZE RFC822)")?;

        let mut body_found = false;
        let mut metadata_only_responses = 0;
        for msg in fetch_result.iter() {
            if msg.uid != Some(uid) {
                continue;
            }
            let Some(body) = msg.body() else {
                metadata_only_responses += 1;
                continue;
            };
            if body_found {
                continue;
            }
            body_found = true;

            let server_size = msg
                .size
                .context("Il server non ha restituito la dimensione del messaggio")?
                as u64;
            if body.len() as u64 != server_size {
                anyhow::bail!(
                    "Dimensione ricevuta non corrispondente per UID {}: server {} byte, ricevuti {} byte",
                    uid,
                    server_size,
                    body.len()
                );
            }
            let parsed_mail =
                parse_mail(body).context("Impossibile leggere le intestazioni del messaggio")?;
            let subject = parsed_mail
                .headers
                .iter()
                .find(|h| h.get_key().eq_ignore_ascii_case("subject"))
                .map(|h| h.get_value())
                .unwrap_or_else(|| "Senza_oggetto".to_string());

let mut hasher = Sha256::new();
            hasher.update(body);
            let full_hash = hex::encode(hasher.finalize());

            // Estrae la data interna della mail e la formatta come YYYYMMDD
            let date_str = msg.internal_date()
                .map(|d| d.format("%Y%m%d").to_string())
                .unwrap_or_else(|| "00000000".to_string());

            // Chiama la funzione con i 3 argomenti nell'ordine esatto: data, oggetto, hash
            let filename = sanitize_filename(&date_str, &subject, &full_hash);
            let filepath = Path::new(&config.export_dir).join(&filename);
            
            let mut file = File::create(&filepath)?;
            file.write_all(body)?;
            file.sync_all()?;
            let local_size = fs::metadata(&filepath)?.len();
            if local_size != server_size {
                anyhow::bail!(
                    "Dimensione del file {} non corrispondente: server {} byte, file {} byte",
                    filename,
                    server_size,
                    local_size
                );
            }

            let _ = events.send(ExportEvent::Log(format!(
                "Salvato: {} ({} byte)",
                filename, local_size
            )));
            exported.push((uid, filepath, server_size, full_hash));
        }
        if metadata_only_responses > 0 && body_found {
            let _ = events.send(ExportEvent::Log(format!(
                "Il server ha restituito anche {metadata_only_responses} risposta/e FETCH senza corpo per UID {uid}; ignorate perché il corpo completo è stato salvato."
            )));
        }
        if !body_found {
            anyhow::bail!(
                "Il server non ha restituito il corpo RFC822 per UID {}",
                uid
            );
        }
    }

    if exported.len() != message_count {
        anyhow::bail!(
            "Numero di messaggi esportati non corrispondente: attesi {}, esportati {}",
            message_count,
            exported.len()
        );
    }

    let _ = events.send(ExportEvent::Log(
        "Verifica presenza e dimensioni dei messaggi sulla casella...".to_string(),
    ));
    let mut verified_count = 0;
    let mut total_size = 0_u64;
    for (uid, filepath, expected_size, _) in &exported {
        let local_size = fs::metadata(filepath)
            .with_context(|| format!("File esportato non trovato: {}", filepath.display()))?
            .len();
        if local_size != *expected_size {
            anyhow::bail!(
                "Dimensione locale cambiata per {}: attesi {} byte, trovati {} byte",
                filepath.display(),
                expected_size,
                local_size
            );
        }

        let remote = imap_session.uid_fetch(uid.to_string(), "(UID RFC822.SIZE)")?;
        let message = remote
            .iter()
            .find(|msg| msg.uid == Some(*uid))
            .with_context(|| {
                format!(
                    "Il messaggio con UID {} non è più presente nella casella",
                    uid
                )
            })?;
        let remote_size = message
            .size
            .context("Il server non ha restituito la dimensione del messaggio in verifica")?
            as u64;
        if remote_size != *expected_size {
            anyhow::bail!(
                "Dimensione remota cambiata per UID {}: esportati {} byte, ora {} byte",
                uid,
                expected_size,
                remote_size
            );
        }
        verified_count += 1;
        total_size += local_size;
    }

    if verified_count != exported.len() {
        anyhow::bail!(
            "Verifica incompleta: {} di {} file confermati",
            verified_count,
            exported.len()
        );
    }
    let _ = events.send(ExportEvent::Log(format!(
        "Verifica completata: {} file su {} messaggi ancora presenti, {} byte totali.",
        verified_count, verified_count, total_size
    )));

    imap_session.logout()?;
    Ok(ExportReceipt {
        mailbox: config.mailbox.clone(),
        uid_validity: selected_mailbox.uid_validity,
        messages: exported
            .into_iter()
            .map(|(uid, path, size, sha256)| ExportedMessage {
                uid,
                size,
                path,
                sha256,
            })
            .collect(),
    })
}

fn delete_exported_messages(
    config: &DeleteConfig,
    receipt: &ExportReceipt,
    events: &Sender<ExportEvent>,
) -> Result<usize> {
    if receipt.messages.is_empty() {
        anyhow::bail!("Non ci sono messaggi esportati da eliminare");
    }
    let expected_uid_validity = receipt
        .uid_validity
        .context("UIDVALIDITY non disponibile: impossibile garantire l'identità dei messaggi")?;

    for message in &receipt.messages {
        let local_size = fs::metadata(&message.path)
            .with_context(|| format!("File EML esportato non trovato: {}", message.path.display()))?
            .len();
        if local_size != message.size || hash_file(&message.path)? != message.sha256 {
            anyhow::bail!(
                "Il file EML {} è assente o è cambiato dopo l'esportazione; nessun messaggio verrà eliminato dalla casella.",
                message.path.display()
            );
        }
    }

    let _ = events.send(ExportEvent::Log(format!(
        "Connessione per eliminare {} messaggi esportati da {}",
        receipt.messages.len(),
        receipt.mailbox
    )));
    let mut session = connect_imap(
        &config.imap_server,
        config.imap_port,
        &config.email,
        &config.password,
    )?;
    let capabilities = session.capabilities()?;
    if !capabilities.has_str("UIDPLUS") {
        anyhow::bail!(
            "Il server non supporta UIDPLUS. Nessun messaggio è stato modificato: senza UID EXPUNGE non è possibile garantire una cancellazione limitata agli UID esportati."
        );
    }

    let selected = session
        .select(&receipt.mailbox)
        .with_context(|| format!("Impossibile riaprire la cartella {}", receipt.mailbox))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        anyhow::bail!(
            "UIDVALIDITY della cartella cambiato (atteso {}, trovato {:?}); nessun messaggio è stato modificato.",
            expected_uid_validity,
            selected.uid_validity
        );
    }

    for batch in receipt.messages.chunks(100) {
        let uid_set = exported_uid_set(batch);
        let _ = events.send(ExportEvent::Log(format!(
            "Ricontrollo identità e dimensioni dei {} messaggi prima della cancellazione",
            batch.len()
        )));
        let fetched = session.uid_fetch(&uid_set, "(UID RFC822.SIZE)")?;
        for expected in batch {
            let message = fetched
                .iter()
                .find(|message| message.uid == Some(expected.uid))
                .with_context(|| {
                    format!(
                        "UID {} non più presente: nessun altro messaggio del gruppo è stato cancellato",
                        expected.uid
                    )
                })?;
            let actual_size = u64::from(message.size.context(
                "Il server non ha restituito la dimensione durante il controllo pre-cancellazione",
            )?);
            if actual_size != expected.size {
                anyhow::bail!(
                    "Dimensione cambiata per UID {} (attesa {}, trovata {}): nessun altro messaggio del gruppo è stato cancellato",
                    expected.uid,
                    expected.size,
                    actual_size
                );
            }
        }
    }

    let mut deleted_count = 0_usize;
    for batch in receipt.messages.chunks(100) {
        let uid_set = exported_uid_set(batch);
        session
            .uid_store(&uid_set, "+FLAGS.SILENT (\\Deleted)")
            .context("Impossibile contrassegnare gli UID esportati per la cancellazione")?;
        session
            .uid_expunge(&uid_set)
            .context("UID STORE riuscito, ma UID EXPUNGE non riuscito; alcuni messaggi possono essere ancora contrassegnati come eliminati")?;
        deleted_count += batch.len();
        let _ = events.send(ExportEvent::Log(format!(
            "Cancellazione mirata completata per {} messaggi",
            batch.len()
        )));
    }

    match session.logout() {
        Ok(()) => {
            let _ = events.send(ExportEvent::Log(
                "Sessione di cancellazione chiusa".to_string(),
            ));
        }
        Err(error) => {
            let _ = events.send(ExportEvent::Log(format!(
                "Avviso: il server non ha completato LOGOUT ({error})"
            )));
        }
    }
    Ok(deleted_count)
}

fn folder_detail(folder: &FolderSummary) -> String {
    let unseen = folder
        .unseen
        .map(|count| format!("{count} non letti"))
        .unwrap_or_else(|| "non letti non disponibili".to_string());
    let period = match (&folder.oldest, &folder.newest) {
        (Some(oldest), Some(newest)) if oldest == newest => oldest.clone(),
        (Some(oldest), Some(newest)) => format!("{oldest} — {newest}"),
        _ => "date non disponibili".to_string(),
    };
    let mut detail = format!(
        "{} messaggi · {} · {}{} · {}{}",
        folder.messages,
        unseen,
        if folder.size_complete { "" } else { "~" },
        format_size(folder.total_size),
        period,
        if folder.dates_complete {
            ""
        } else {
            " (date parziali)"
        }
    );
    if !folder.size_complete {
        detail.push_str(" (dimensioni parziali)");
    }
    detail
}

fn prompt_account(state: &AppState, theme: &ColorfulTheme) -> Result<SavedAccount> {
    let mut choices = state
        .saved_accounts
        .iter()
        .map(|account| {
            format!(
                "{} — {}:{}",
                account.email, account.imap_server, account.imap_port
            )
        })
        .collect::<Vec<_>>();
    choices.push("Inserisci una nuova casella".to_string());

    let choice = if state.saved_accounts.is_empty() {
        None
    } else {
        Some(
            Select::with_theme(theme)
                .with_prompt("Scegli la casella")
                .items(&choices)
                .default(0)
                .interact()?,
        )
    };

    if let Some(index) = choice
        && index < state.saved_accounts.len()
    {
        return Ok(state.saved_accounts[index].clone());
    }

    let imap_server = Input::<String>::with_theme(theme)
        .with_prompt("Server IMAP")
        .default(state.imap_server.clone())
        .validate_with(|value: &String| {
            if value.trim().is_empty() || value.chars().any(char::is_whitespace) {
                Err("Inserisci un nome host valido")
            } else {
                Ok(())
            }
        })
        .interact_text()?;
    let default_port = state
        .imap_port
        .parse::<u16>()
        .context("La porta IMAP salvata non è valida")?;
    let imap_port = Input::<u16>::with_theme(theme)
        .with_prompt("Porta IMAP TLS")
        .default(default_port)
        .validate_with(|port: &u16| {
            if *port == 0 {
                Err("La porta deve essere compresa tra 1 e 65535")
            } else {
                Ok(())
            }
        })
        .interact_text()?;
    let email = Input::<String>::with_theme(theme)
        .with_prompt("Indirizzo PEC")
        .validate_with(|value: &String| {
            if !value.contains('@') || value.trim() != value {
                Err("Inserisci un indirizzo email valido")
            } else {
                Ok(())
            }
        })
        .interact_text()?;

    Ok(SavedAccount {
        imap_server,
        imap_port,
        email,
    })
}

fn run_check_with_progress(config: CheckConfig, log: &mut File) -> Result<MailboxReport> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = run_check(&config, &sender).map_err(|error| format!("{error:#}"));
        let _ = sender.send(ExportEvent::CheckFinished(result));
    });

    loop {
        match receiver
            .recv()
            .context("Il controllo IMAP si è interrotto inaspettatamente")?
        {
            ExportEvent::Log(message) => {
                print_progress(&message);
                write_log(log, &message)?;
            }
            ExportEvent::CheckFinished(Ok(report)) => {
                write_log(log, "Verifica IMAP completata")?;
                return Ok(report);
            }
            ExportEvent::CheckFinished(Err(error)) => {
                write_log(log, &format!("ERRORE verifica IMAP: {error}"))?;
                anyhow::bail!(error);
            }
            ExportEvent::Finished(_) | ExportEvent::DeleteFinished(_) => {
                anyhow::bail!("Risposta inattesa durante il controllo IMAP")
            }
        }
    }
}

fn run_export_with_progress(config: ExportConfig, log: &mut File) -> Result<ExportReceipt> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = run_export(&config, &sender).map_err(|error| format!("{error:#}"));
        let _ = sender.send(ExportEvent::Finished(result));
    });

    loop {
        match receiver
            .recv()
            .context("L'esportazione si è interrotta inaspettatamente")?
        {
            ExportEvent::Log(message) => {
                print_progress(&message);
                write_log(log, &message)?;
            }
            ExportEvent::Finished(Ok(receipt)) => {
                write_log(log, "Esportazione completata")?;
                return Ok(receipt);
            }
            ExportEvent::Finished(Err(error)) => {
                write_log(log, &format!("ERRORE esportazione: {error}"))?;
                anyhow::bail!(error);
            }
            ExportEvent::CheckFinished(_) | ExportEvent::DeleteFinished(_) => {
                anyhow::bail!("Risposta inattesa durante l'esportazione")
            }
        }
    }
}

fn run_delete_with_progress(
    config: DeleteConfig,
    receipt: ExportReceipt,
    log: &mut File,
) -> Result<usize> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let result = delete_exported_messages(&config, &receipt, &sender)
            .map_err(|error| format!("{error:#}"));
        let _ = sender.send(ExportEvent::DeleteFinished(result));
    });

    loop {
        match receiver
            .recv()
            .context("La cancellazione IMAP si è interrotta inaspettatamente")?
        {
            ExportEvent::Log(message) => {
                print_progress(&message);
                write_log(log, &message)?;
            }
            ExportEvent::DeleteFinished(Ok(count)) => {
                write_log(log, &format!("Cancellazione completata: {count} messaggi"))?;
                return Ok(count);
            }
            ExportEvent::DeleteFinished(Err(error)) => {
                write_log(log, &format!("ERRORE cancellazione: {error}"))?;
                anyhow::bail!(error);
            }
            ExportEvent::Finished(_) | ExportEvent::CheckFinished(_) => {
                anyhow::bail!("Risposta inattesa durante la cancellazione")
            }
        }
    }
}

fn run_wizard(log: &mut File) -> Result<()> {
    let theme = ColorfulTheme::default();
    print_section("NUOVA SESSIONE");

    loop {
        let mut state = AppState::load()?;
        let account = prompt_account(&state, &theme)?;
        let password = prompt_password()?;
        state.save_account(&account)?;

        print_section(&format!("ANALISI CASELLA  {}", account.email));
        write_log(
            log,
            &format!(
                "Avvio verifica per {} su {}:{}",
                account.email, account.imap_server, account.imap_port
            ),
        )?;
        let report = run_check_with_progress(
            CheckConfig {
                imap_server: account.imap_server.clone(),
                imap_port: account.imap_port,
                email: account.email.clone(),
                password: password.clone(),
            },
            log,
        )?;

        let selectable = report
            .folders
            .iter()
            .filter(|folder| folder.selectable)
            .collect::<Vec<_>>();
        let containers = report.folders.len() - selectable.len();
        println!(
            "  {} {}",
            style("✔").green().bold(),
            style("Connessione TLS e autenticazione riuscite")
                .green()
                .bold()
        );
        println!(
            "  {} cartelle selezionabili{}",
            style(selectable.len()).bold().white(),
            if containers > 0 {
                format!(
                    "  {} contenitori non selezionabili",
                    style(format!("(+{containers})")).dim()
                )
            } else {
                String::new()
            }
        );
        println!("  {} {}", style("Quota").bold(), report.quota);
        println!(
            "  {} {}",
            style("Capability").bold(),
            style(report.capabilities.join(", ")).dim()
        );
        write_log(
            log,
            &format!(
                "Report: {} cartelle totali, quota: {}",
                report.folders.len(),
                report.quota
            ),
        )?;
        print_section("CARTELLE E CONTENUTO");
        print_folder_report(&selectable);
        if selectable.is_empty() {
            anyhow::bail!("Il server non ha restituito cartelle selezionabili.");
        }

        loop {
            let folder_choices = selectable
                .iter()
                .map(|folder| {
                    format!(
                        "{}  ·  {} msg  ·  {}  ·  {}",
                        folder.name,
                        folder.messages,
                        format_size(folder.total_size),
                        match (&folder.oldest, &folder.newest) {
                            (Some(oldest), Some(newest)) if oldest == newest => oldest.clone(),
                            (Some(oldest), Some(newest)) => format!("{oldest} — {newest}"),
                            _ => "date n.d.".to_string(),
                        }
                    )
                })
                .collect::<Vec<_>>();
            let default_folder = selectable
                .iter()
                .position(|folder| folder.name.eq_ignore_ascii_case("INBOX"))
                .unwrap_or(0);
            let folder_index = Select::with_theme(&theme)
                .with_prompt("Scegli la cartella da esportare")
                .items(&folder_choices)
                .default(default_folder)
                .interact()?;
            let mailbox = selectable[folder_index].name.clone();
            let selected_folder = selectable[folder_index];
            let start_default = selected_folder.oldest.clone().unwrap_or_default();
            let end_default = selected_folder.newest.clone().unwrap_or_default();
            let start_input = Input::<String>::with_theme(&theme)
                .with_prompt("Data iniziale del periodo (AAAA-MM-GG)")
                .default(start_default)
                .validate_with(|value: &String| {
                    if NaiveDate::parse_from_str(value, "%Y-%m-%d").is_err() {
                        Err("Inserisci una data valida nel formato AAAA-MM-GG")
                    } else {
                        Ok(())
                    }
                })
                .interact_text()?;
            let start_date = NaiveDate::parse_from_str(&start_input, "%Y-%m-%d")
                .context("Data iniziale non valida")?;
            let end_input = Input::<String>::with_theme(&theme)
                .with_prompt("Data finale del periodo (AAAA-MM-GG)")
                .default(end_default)
                .validate_with(|value: &String| {
                    match NaiveDate::parse_from_str(value, "%Y-%m-%d") {
                        Ok(end_date) if end_date >= start_date => Ok(()),
                        Ok(_) => Err("La data finale non può precedere quella iniziale"),
                        Err(_) => Err("Inserisci una data valida nel formato AAAA-MM-GG"),
                    }
                })
                .interact_text()?;
            let (start_date, end_date, search_query) = imap_date_period(&start_input, &end_input)?;

            let export_dir = Input::<String>::with_theme(&theme)
                .with_prompt("Cartella in cui salvare i file EML completi (allegati inclusi)")
                .validate_with(|value: &String| {
                    if value.trim().is_empty() {
                        Err("Inserisci una cartella di destinazione")
                    } else {
                        Ok(())
                    }
                })
                .interact_text()?;

            print_section("RIEPILOGO ESPORTAZIONE");
            println!("  {:<15} {}", style("Casella").bold(), account.email);
            println!("  {:<15} {}", style("Cartella IMAP").bold(), mailbox);
            println!(
                "  {:<15} {} — {}",
                style("Periodo").bold(),
                style(start_date).cyan(),
                style(end_date).cyan()
            );
            println!("  {:<15} {}", style("Destinazione").bold(), export_dir);
            println!(
                "  {:<15} EML completo, allegati inclusi",
                style("Formato").bold()
            );
            if Confirm::with_theme(&theme)
                .with_prompt("Confermi l'avvio dell'esportazione?")
                .default(false)
                .interact()?
            {
                print_section("ESPORTAZIONE E VERIFICA");
                write_log(
                    log,
                    &format!(
                        "Avvio esportazione per {} in {mailbox}, periodo {} — {}, destinazione {}",
                        account.email, start_date, end_date, export_dir
                    ),
                )?;
                let receipt = run_export_with_progress(
                    ExportConfig {
                        imap_server: account.imap_server.clone(),
                        imap_port: account.imap_port,
                        email: account.email.clone(),
                        password: password.clone(),
                        export_dir,
                        mailbox,
                        search_query,
                    },
                    log,
                )?;
                println!(
                    "\n  {} {}",
                    style("✔").green().bold(),
                    style("Esportazione e verifica completate").green().bold()
                );
                if !receipt.messages.is_empty() {
                    let prompt = format!(
                        "Esportazione verificata: vuoi eliminare dalla casella {} i {} messaggi appena esportati? I file EML locali resteranno intatti.",
                        receipt.mailbox,
                        receipt.messages.len()
                    );
                    if Confirm::with_theme(&theme)
                        .with_prompt(prompt)
                        .default(false)
                        .interact()?
                    {
                        print_section("ELIMINAZIONE MIRATA");
                        write_log(
                            log,
                            &format!(
                                "Confermata eliminazione di {} UID esportati e verificati dalla cartella {}",
                                receipt.messages.len(),
                                receipt.mailbox
                            ),
                        )?;
                        match run_delete_with_progress(
                            DeleteConfig {
                                imap_server: account.imap_server.clone(),
                                imap_port: account.imap_port,
                                email: account.email.clone(),
                                password: password.clone(),
                            },
                            receipt,
                            log,
                        ) {
                            Ok(count) => println!(
                                "  {} Eliminati dalla casella {} messaggi. I file EML locali sono stati mantenuti.",
                                style("✔").green().bold(),
                                count
                            ),
                            Err(error) => {
                                eprintln!(
                                    "  {} Cancellazione non completata: {error:#}",
                                    style("!").yellow().bold()
                                );
                                write_log(
                                    log,
                                    &format!("Cancellazione non completata: {error:#}"),
                                )?;
                            }
                        }
                    } else {
                        println!("  Messaggi originali lasciati sulla casella.");
                        write_log(
                            log,
                            "Cancellazione rifiutata; messaggi lasciati sulla casella",
                        )?;
                    }
                } else {
                    println!("  Nessun messaggio esportato: non c'è nulla da eliminare.");
                }
            } else {
                println!(
                    "  {} Esportazione annullata; nessun messaggio è stato scaricato.",
                    style("·").yellow()
                );
            }

            if !Confirm::with_theme(&theme)
            .with_prompt(
                "Vuoi specificare un altro periodo o cambiare cartella per questa stessa casella?",
            )
            .default(false)
            .interact()?
        {
            break;
        }
        }

        if !Confirm::with_theme(&theme)
            .with_prompt("Vuoi verificare un'altra casella?")
            .default(false)
            .interact()?
        {
            break;
        }
        println!();
    }

    Ok(())
}

fn main() -> Result<()> {
    let (log_path, mut log) = open_diagnostic_log()?;
    print_banner(&log_path);
    if let Err(error) = run_wizard(&mut log) {
        eprintln!("\nOperazione non completata: {error:#}");
        write_log(&mut log, &format!("ERRORE finale: {error:#}"))?;
        std::process::exit(1);
    }
    Ok(())
}
