//! Instalação do SOLUDESK com serviço do Windows (funciona antes do login).
//!
//! Faz o mesmo que a instalação completa do RustDesk, mas sem script `.bat`:
//! nada de `reg`/`sc`/`netsh` em linha de comando, nada de política de
//! segurança (SoftwareSASGeneration) e nenhuma regra de firewall. Tudo pela API
//! do Windows, num processo que o próprio usuário elevou pelo UAC.
//!
//! - Arquivos em `%ProgramFiles%\SOLUDESK` (pasta protegida: o serviço roda
//!   como SYSTEM e não pode executar nada de pasta que o usuário consegue alterar).
//! - Serviço "SOLUDESK" (`soludesk.exe --service`, início automático). Ele abre
//!   o servidor na sessão ativa, inclusive na tela de login.
//! - Entrada em "Aplicativos instalados" (HKLM), atalhos para todos os usuários
//!   e o ícone da bandeja ao entrar no Windows.
//! - ID, senha e configurações do usuário levados para o serviço na primeira instalação.
//! - A instalação só para o usuário (se houver) é removida, para não ficarem dois.

use super::{
    get_default_install_path, installer_shell::shortcut_bytes, is_current_process_elevated,
    is_installed, is_user_installed, run_uac, user_uninstall, wait_for_previous_instance,
    ResultType, SOLUDESK_VERSION, WAIT_PID_ARG,
};
use hbb_common::{anyhow::anyhow, bail, config, log};
use std::{
    ffi::OsString,
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    time::Duration,
};
use windows_service::{
    service::{
        ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceState,
        ServiceType,
    },
    service_manager::{ServiceManager, ServiceManagerAccess},
};
use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};

/// Processo elevado que instala ou atualiza a versão com serviço.
pub const SERVICE_INSTALL_ARG: &str = "--soludesk-service-install";
/// Processo elevado que remove a versão com serviço.
pub const SERVICE_UNINSTALL_ARG: &str = "--soludesk-service-uninstall";
const UNINSTALL_KEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\SOLUDESK";
const IMPORT_DIR: &str = "config-import";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn app_name() -> String {
    crate::get_app_name()
}

fn install_dir() -> PathBuf {
    PathBuf::from(get_default_install_path())
}

fn installed_exe() -> PathBuf {
    install_dir().join(format!("{}.exe", app_name().to_lowercase()))
}

fn known_folder(id: &windows::core::GUID) -> ResultType<PathBuf> {
    super::soludesk_user::known_folder(id)
}

/// O SOLUDESK com serviço está instalado neste computador.
pub fn is_service_install() -> bool {
    is_installed() && service_exists()
}

fn service_exists() -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(app_name(), ServiceAccess::QUERY_STATUS))
        .is_ok()
}

/// Este processo é o SOLUDESK instalado com serviço (em Arquivos de Programas).
pub fn is_running_from_service_install() -> bool {
    match std::env::current_exe() {
        Ok(exe) => {
            is_service_install()
                && exe.to_string_lossy().to_lowercase()
                    == installed_exe().to_string_lossy().to_lowercase()
        }
        Err(_) => false,
    }
}

/// Pede ao Windows (UAC) para instalar ou atualizar a versão com serviço a
/// partir deste executável. `Ok(true)`: aceito; este processo deve fechar.
pub fn request_service_install() -> ResultType<bool> {
    let exe = std::env::current_exe()?.to_string_lossy().to_string();
    let arg = format!(
        "{} {}{}",
        SERVICE_INSTALL_ARG,
        WAIT_PID_ARG,
        std::process::id()
    );
    run_uac(&exe, &arg)
}

/// Pede ao Windows (UAC) para remover a versão com serviço.
pub fn request_service_uninstall() -> ResultType<bool> {
    let exe = std::env::current_exe()?.to_string_lossy().to_string();
    run_uac(&exe, SERVICE_UNINSTALL_ARG)
}

fn open_service_for_control() -> Option<windows_service::service::Service> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
    manager
        .open_service(
            app_name(),
            ServiceAccess::QUERY_STATUS
                | ServiceAccess::STOP
                | ServiceAccess::START
                | ServiceAccess::DELETE
                | ServiceAccess::CHANGE_CONFIG,
        )
        .ok()
}

fn stop_service() {
    let Some(service) = open_service_for_control() else {
        return;
    };
    if let Ok(status) = service.query_status() {
        if status.current_state != ServiceState::Stopped {
            if let Err(e) = service.stop() {
                log::warn!("Não foi possível parar o serviço: {}", e);
            }
        }
    }
    for _ in 0..30 {
        match service.query_status() {
            Ok(s) if s.current_state == ServiceState::Stopped => break,
            Err(_) => break,
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Fecha os outros processos do SOLUDESK que rodam da pasta `dir` (bandeja,
/// janelas de conexão), para os arquivos poderem ser substituídos ou apagados.
fn kill_processes_in(dir: &Path) {
    use hbb_common::sysinfo::System;
    let dir = dir.to_string_lossy().to_lowercase();
    let me = std::process::id();
    let mut sys = System::new();
    sys.refresh_processes();
    let me = hbb_common::sysinfo::Pid::from_u32(me);
    for (pid, p) in sys.processes().iter() {
        if *pid == me {
            continue;
        }
        let exe = p.exe().to_string_lossy().to_lowercase();
        if !exe.is_empty() && exe.starts_with(&dir) {
            p.kill();
        }
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> ResultType<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            if entry.file_name() == IMPORT_DIR {
                continue;
            }
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|e| anyhow!("Não foi possível copiar {}: {}", to.display(), e))?;
        }
    }
    Ok(())
}

fn dir_size_kb(dir: &Path) -> u64 {
    fn walk(p: &Path) -> u64 {
        let Ok(rd) = fs::read_dir(p) else { return 0 };
        rd.flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => walk(&e.path()),
                Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
                Err(_) => 0,
            })
            .sum()
    }
    walk(dir) / 1024
}

fn write_shortcut(path: &Path, target: &str, args: Option<&str>) -> ResultType<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, shortcut_bytes(target, args, Some(target))?)?;
    Ok(())
}

fn shortcut_paths() -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{
        FOLDERID_CommonPrograms, FOLDERID_CommonStartup, FOLDERID_PublicDesktop,
    };
    let name = app_name();
    let mut v = Vec::new();
    if let Ok(d) = known_folder(&FOLDERID_PublicDesktop) {
        v.push(d.join(format!("{}.lnk", name)));
    }
    if let Ok(d) = known_folder(&FOLDERID_CommonPrograms) {
        v.push(d.join(&name));
    }
    if let Ok(d) = known_folder(&FOLDERID_CommonStartup) {
        v.push(d.join(format!("{} Tray.lnk", name)));
    }
    v
}

fn write_shortcuts(exe: &str) -> ResultType<()> {
    use windows::Win32::UI::Shell::{
        FOLDERID_CommonPrograms, FOLDERID_CommonStartup, FOLDERID_PublicDesktop,
    };
    let name = app_name();
    write_shortcut(
        &known_folder(&FOLDERID_PublicDesktop)?.join(format!("{}.lnk", name)),
        exe,
        None,
    )?;
    write_shortcut(
        &known_folder(&FOLDERID_CommonPrograms)?
            .join(&name)
            .join(format!("{}.lnk", name)),
        exe,
        None,
    )?;
    // Ícone da bandeja para cada usuário que entrar no Windows.
    write_shortcut(
        &known_folder(&FOLDERID_CommonStartup)?.join(format!("{} Tray.lnk", name)),
        exe,
        Some("--tray"),
    )?;
    Ok(())
}

fn write_uninstall_entry(dir: &Path, exe: &str) -> ResultType<()> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let (key, _) = hklm.create_subkey(UNINSTALL_KEY)?;
    key.set_value("DisplayName", &app_name())?;
    key.set_value("DisplayIcon", &exe.to_owned())?;
    key.set_value("DisplayVersion", &SOLUDESK_VERSION.to_owned())?;
    key.set_value("Version", &SOLUDESK_VERSION.to_owned())?;
    key.set_value("BuildDate", &crate::BUILD_DATE.to_owned())?;
    key.set_value("InstallLocation", &dir.to_string_lossy().to_string())?;
    key.set_value("Publisher", &app_name())?;
    key.set_value("UninstallString", &format!("\"{}\" --uninstall", exe))?;
    key.set_value("EstimatedSize", &(dir_size_kb(dir).min(u32::MAX as u64) as u32))?;
    key.set_value("NoModify", &1u32)?;
    key.set_value("NoRepair", &1u32)?;
    key.set_value("WindowsInstaller", &0u32)?;
    Ok(())
}

fn service_info(exe: &Path) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(app_name()),
        display_name: OsString::from(format!("{} Service", app_name())),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec![OsString::from("--service")],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    }
}

fn create_or_update_service(exe: &Path) -> ResultType<()> {
    let info = service_info(exe);
    let description = "Acesso remoto SOLUDESK: permite atendimento mesmo antes do login no Windows.";
    if let Some(service) = open_service_for_control() {
        service.change_config(&info)?;
        service.set_description(description).ok();
        service.start::<&str>(&[])?;
        return Ok(());
    }
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let service = manager.create_service(
        &info,
        ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
    )?;
    service.set_description(description).ok();
    service.start::<&str>(&[])?;
    Ok(())
}

/// Pasta de configuração do serviço (ele roda como SYSTEM, que o SOLUDESK
/// redireciona para o perfil LocalService).
fn service_config_dir() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    PathBuf::from(root)
        .join("ServiceProfiles\\LocalService\\AppData\\Roaming")
        .join(app_name())
        .join("config")
}

/// Leva o ID, a senha e as configurações do usuário para o serviço (só na
/// primeira instalação, com o serviço ainda parado).
fn copy_config_to_service() {
    let main = config::Config::file();
    if !main.exists() {
        return;
    }
    let target = service_config_dir();
    if let Err(e) = fs::create_dir_all(&target) {
        log::warn!("Pasta de configuração do serviço não criada: {}", e);
        return;
    }
    for f in [main, config::Config2::file()].iter() {
        if let Some(name) = f.file_name() {
            if f.exists() {
                match fs::copy(f, target.join(name)) {
                    Ok(_) => log::info!("Configuração levada para o serviço: {:?}", name),
                    Err(e) => log::warn!("Falha ao copiar {:?} para o serviço: {}", name, e),
                }
            }
        }
    }
}

/// Chamado pelo serviço ao iniciar (como SYSTEM): se houver uma pasta
/// `config-import` ao lado do executável, importa e apaga (reserva; a instalação
/// normal já grava direto no perfil do serviço).
pub fn import_pending_config() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(dir) = exe.parent() else { return };
    let src = dir.join(IMPORT_DIR);
    if !src.is_dir() {
        return;
    }
    let main = config::Config::file();
    let second = config::Config2::file();
    let pairs = [
        (src.join(main.file_name().unwrap_or_default()), main.clone()),
        (src.join(second.file_name().unwrap_or_default()), second.clone()),
    ];
    for (from, to) in pairs.iter() {
        if from.is_file() {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent).ok();
            }
            match fs::copy(from, to) {
                Ok(_) => log::info!("Configuração importada para o serviço: {}", to.display()),
                Err(e) => log::warn!("Falha ao importar configuração para {}: {}", to.display(), e),
            }
        }
    }
    fs::remove_dir_all(&src).ok();
}

/// Abre o SOLUDESK instalado como o usuário comum (sem administrador).
fn open_as_user(exe: &Path) {
    std::process::Command::new("explorer.exe")
        .arg(exe)
        .spawn()
        .ok();
}

fn retry<T>(mut f: impl FnMut() -> ResultType<T>) -> ResultType<T> {
    let mut last = None;
    for _ in 0..15 {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("falha desconhecida")))
}

/// Instala ou atualiza a versão com serviço. Roda no processo elevado.
pub fn do_service_install(old_pid: Option<u32>) -> ResultType<()> {
    if !is_current_process_elevated() {
        bail!("a instalação com serviço precisa da confirmação de administrador");
    }
    if let Some(pid) = old_pid {
        wait_for_previous_instance(pid);
    }
    let src = std::env::current_exe()?
        .parent()
        .ok_or_else(|| anyhow!("pasta do executável inválida"))?
        .to_path_buf();
    let dir = install_dir();
    let exe = installed_exe();
    let first_install = !service_exists();
    log::info!(
        "Instalando SOLUDESK {} com serviço em {} (primeira vez: {})",
        SOLUDESK_VERSION,
        dir.display(),
        first_install
    );

    stop_service();
    if src.to_string_lossy().to_lowercase() != dir.to_string_lossy().to_lowercase() {
        kill_processes_in(&dir);
        retry(|| copy_dir_all(&src, &dir))?;
    }
    if !exe.exists() {
        bail!("o executável não foi encontrado em {}", exe.display());
    }
    if first_install {
        copy_config_to_service();
    }
    let exe_s = exe.to_string_lossy().to_string();
    write_uninstall_entry(&dir, &exe_s)?;
    if let Err(e) = write_shortcuts(&exe_s) {
        log::warn!("Atalhos não criados: {}", e);
    }
    retry(|| create_or_update_service(&exe))?;
    log::info!("Serviço do SOLUDESK instalado e iniciado");

    // Sem duas instalações: remove a só-para-o-usuário (e a tarefa de administrador).
    if is_user_installed() {
        if let Err(e) = user_uninstall() {
            log::warn!("Instalação por usuário não removida: {}", e);
        }
    }
    open_as_user(&exe);
    Ok(())
}

/// Remove a versão com serviço. Roda no processo elevado, a partir da pasta
/// instalada; a pasta é apagada logo depois que este processo fecha.
pub fn do_service_uninstall() -> ResultType<()> {
    if !is_current_process_elevated() {
        bail!("a desinstalação precisa da confirmação de administrador");
    }
    let dir = install_dir();
    stop_service();
    if let Some(service) = open_service_for_control() {
        service.delete().ok();
    }
    kill_processes_in(&dir);
    RegKey::predef(HKEY_LOCAL_MACHINE)
        .delete_subkey_all(UNINSTALL_KEY)
        .ok();
    for p in shortcut_paths() {
        if p.is_dir() {
            fs::remove_dir_all(&p).ok();
        } else {
            fs::remove_file(&p).ok();
        }
    }
    if dir.join(format!("{}.exe", app_name().to_lowercase())).exists() {
        let script = format!(
            "ping 127.0.0.1 -n 3 > nul & rmdir /s /q \"{}\"",
            dir.to_string_lossy()
        );
        std::process::Command::new("cmd")
            .args(["/c", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok();
    }
    log::info!("SOLUDESK com serviço removido");
    Ok(())
}
