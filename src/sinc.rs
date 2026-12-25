//! Conversa com o servidor: uma linha de execução envia a fila, outra escuta o que mudou.
//! As regras de quem muda o quê ficam no servidor; aqui só se repete o necessário para a tela.
use crate::{usar, Estado, Perfil};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    io,
    sync::{
        atomic::{AtomicU64, Ordering::SeqCst},
        LazyLock, Mutex, OnceLock,
    },
    thread::{self, Thread},
    time::Duration,
};
use tauri::{AppHandle, Manager};
use tungstenite::{client::IntoClientRequest, stream::MaybeTlsStream, Error as ErroWs, Message};

/// Endereço do servidor, definido ao compilar. Sem ele o app funciona sozinho, como antes.
const SERVIDOR: Option<&str> = option_env!("RATOFLIX_SERVIDOR");
const SINAL_DE_VIDA: Duration = Duration::from_secs(20);

/// No disco e no fio o formato é o mesmo.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(tag = "acao", rename_all = "lowercase")]
pub enum Mudanca {
    Criar { item: Map<String, Value> },
    Editar { id: u64, campos: Map<String, Value> },
    Apagar { id: u64 },
    Importar { itens: Vec<Map<String, Value>> },
    Dizer { uid: String, texto: String },
}

#[derive(Deserialize)]
pub struct Aviso {
    pub versao: u64,
    pub completo: bool,
    pub itens: Vec<Value>,
}

/// Conversa e novidades. Ficam no servidor; aqui só na memória, para a tela.
#[derive(Deserialize)]
struct Novidades {
    completo: bool,
    eventos: Vec<Value>,
}

#[derive(Clone, Copy, Serialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
enum Situacao {
    #[default]
    Conectando,
    Ligado,
    SemInternet,
    Recusado,
    /// A maeda entrou antes de o rato subir a lista.
    Espera,
}

#[derive(Default)]
pub struct Sinc {
    codigo: Mutex<Option<String>>,
    situacao: Mutex<Situacao>,
    erro: Mutex<String>,
    /// `None` até o histórico chegar.
    eventos: Mutex<Option<Vec<Value>>>,
    /// Muda a cada entrada ou saída; o que era da conexão anterior é descartado.
    geracao: AtomicU64,
    enviador: OnceLock<Thread>,
    ouvinte: OnceLock<Thread>,
}

fn com<T, R>(m: &Mutex<T>, f: impl FnOnce(&mut T) -> R) -> R {
    f(&mut m.lock().unwrap_or_else(|e| e.into_inner()))
}

impl Sinc {
    fn codigo(&self) -> Option<String> {
        com(&self.codigo, |c| c.clone())
    }
    pub fn tem_o_que_enviar(&self) {
        if let Some(t) = self.enviador.get() {
            t.unpark();
        }
    }
    fn trocar_codigo(&self, codigo: Option<String>) {
        com(&self.codigo, |c| *c = codigo);
        com(&self.situacao, |s| *s = Situacao::Conectando);
        com(&self.erro, String::clear);
        com(&self.eventos, |e| *e = None);
        self.geracao.fetch_add(1, SeqCst);
        self.tem_o_que_enviar();
        if let Some(t) = self.ouvinte.get() {
            t.unpark();
        }
    }
}

/// A resposta do envio e o aviso podem trazer o mesmo evento, em qualquer ordem.
fn juntar_eventos(tenho: &mut Option<Vec<Value>>, n: Novidades) {
    if n.completo {
        *tenho = Some(vec![]);
    }
    let Some(tenho) = tenho else { return }; // o histórico ainda vem, e traz estes
    for e in n.eventos {
        if !tenho.iter().any(|t| t["id"] == e["id"]) {
            tenho.push(e);
        }
    }
    tenho.sort_by_key(|e| e["id"].as_u64());
}

fn cofre(app: &AppHandle) -> Result<keyring::Entry, String> {
    // O identificador separa o app de verdade das cópias de teste.
    keyring::Entry::new(&app.config().identifier, "codigo").map_err(|e| format!("Não consegui abrir o cofre do Windows. ({e})"))
}

fn na_tela(app: &AppHandle, js: &str) {
    if let Some(j) = app.get_webview_window("main") {
        let _ = j.eval(js);
    }
}

fn mudar_situacao(app: &AppHandle, nova: Situacao) {
    let antes = com(&app.state::<Sinc>().situacao, |s| std::mem::replace(s, nova));
    if antes != nova {
        na_tela(app, "verConexao()");
    }
}

fn cliente() -> &'static ureq::Agent {
    static CLIENTE: LazyLock<ureq::Agent> = LazyLock::new(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .user_agent("ratoflix")
            .tls_config(crate::imdb::tls_do_windows())
            .build()
            .into()
    });
    &CLIENTE
}

#[tauri::command(async)]
pub fn conexao(sinc: tauri::State<Sinc>, estado: Estado) -> Result<Value, String> {
    let (perfil, pendentes) = usar(&estado, |l| Ok((l.d.perfil, l.d.fila.len())))?;
    Ok(json!({
        "disponivel": SERVIDOR.is_some(),
        "perfil": perfil,
        "situacao": com(&sinc.situacao, |s| *s),
        "pendentes": pendentes,
        "erro": com(&sinc.erro, |e| e.clone()),
    }))
}

#[tauri::command(async)]
pub fn eventos(sinc: tauri::State<Sinc>, estado: Estado) -> Result<Value, String> {
    let saindo = usar(&estado, |l| Ok(l.d.fila.iter().filter(|m| matches!(m, Mudanca::Dizer { .. })).cloned().collect::<Vec<_>>()))?;
    Ok(json!({ "eventos": com(&sinc.eventos, |e| e.clone()), "saindo": saindo }))
}

/// Aceita a linha inteira do convite ("maeda: maeda-abcde-…"), com espaços ou aspas em volta.
fn so_o_codigo(colado: &str) -> Option<String> {
    let c = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    colado.split(|x| !c(x)).find(|p| (20..=100).contains(&p.len())).map(String::from)
}

#[tauri::command(async)]
pub fn conectar(app: AppHandle, codigo: String) -> Result<Perfil, String> {
    let servidor = SERVIDOR.ok_or("Esta versão ainda não tem servidor.")?;
    let codigo = so_o_codigo(&codigo).ok_or("Isso não parece um código de convite. Confira se copiou inteiro.")?;
    let perguntar = || cliente().get(format!("{servidor}/eu")).header("Authorization", format!("Bearer {codigo}")).call();
    let mut r = perguntar();
    // O servidor dorme quando ninguém usa; os primeiros pedidos o acordam e podem falhar.
    for _ in 0..4 {
        if !r.as_ref().is_ok_and(|r| r.status().is_server_error()) {
            break;
        }
        thread::sleep(Duration::from_secs(2));
        r = perguntar();
    }
    let mut r = r.map_err(|_| "Não consegui falar com o servidor. Confira a internet.")?;
    let perfil = match r.status().as_u16() {
        200 => r.body_mut().read_json::<Value>().ok().and_then(|v| Perfil::deserialize(&v["perfil"]).ok()),
        401 => return Err("Esse código não existe. Confira se copiou inteiro.".into()),
        _ => None,
    }
    .ok_or("O servidor não respondeu direito. Tente de novo daqui a pouco.")?;

    usar(&app.state(), |l| l.pode_entrar(perfil))?;
    cofre(&app)?.set_password(&codigo).map_err(|e| format!("Não consegui guardar o código no cofre do Windows. ({e})"))?;
    usar(&app.state(), |l| l.entrar(perfil))?;
    app.state::<Sinc>().trocar_codigo(Some(codigo));
    Ok(perfil)
}

#[tauri::command(async)]
pub fn desconectar(app: AppHandle) -> Result<(), String> {
    usar(&app.state(), |l| l.sair())?;
    app.state::<Sinc>().trocar_codigo(None);
    match cofre(&app)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("Saiu, mas o código continua no cofre do Windows. ({e})")),
    }
}

pub fn iniciar(app: &AppHandle) {
    let Some(servidor) = SERVIDOR else { return };
    let sinc = app.state::<Sinc>();
    if usar(&app.state(), |l| Ok(l.d.perfil.is_some())) == Ok(true) {
        let codigo = cofre(app).ok().and_then(|c| c.get_password().ok());
        if codigo.is_none() {
            com(&sinc.situacao, |s| *s = Situacao::Recusado);
        }
        com(&sinc.codigo, |c| *c = codigo);
    }
    let (a, b) = (app.clone(), app.clone());
    let _ = sinc.enviador.set(thread::spawn(move || enviar(a, servidor)).thread().clone());
    let _ = sinc.ouvinte.set(thread::spawn(move || escutar(b, servidor)).thread().clone());
}

/// Manda a fila, uma mudança por vez e em ordem. Só sai da fila o que o servidor respondeu.
fn enviar(app: AppHandle, servidor: &str) {
    let sinc = app.state::<Sinc>();
    let mut espera = 2;
    loop {
        let geracao = sinc.geracao.load(SeqCst);
        let proxima = usar(&app.state(), |l| Ok(l.proxima())).ok().flatten();
        let (Some(mudanca), Some(codigo)) = (proxima, sinc.codigo()) else {
            thread::park();
            continue;
        };
        let resposta = cliente()
            .post(format!("{servidor}/mudar"))
            .header("Authorization", format!("Bearer {codigo}"))
            .send_json(&mudanca)
            .map(|mut r| (r.status().as_u16(), r.body_mut().read_json::<Value>().unwrap_or_default()));
        if geracao != sinc.geracao.load(SeqCst) {
            continue;
        }
        match resposta {
            Ok((200, corpo)) => {
                espera = 2;
                if usar(&app.state(), |l| l.confirmar(&corpo)).is_err() {
                    thread::park_timeout(Duration::from_secs(10)); // disco cheio, por exemplo: reenviar não faz mal
                }
                if matches!(mudanca, Mudanca::Dizer { .. }) {
                    // Já mostra como enviada, sem esperar o aviso nem redesenhar a lista.
                    com(&sinc.eventos, |e| juntar_eventos(e, Novidades { completo: false, eventos: vec![corpo["evento"].clone()] }));
                    na_tela(&app, "verEventos()");
                } else {
                    na_tela(&app, "atualizar()");
                }
            }
            Ok((401, _)) => {
                mudar_situacao(&app, Situacao::Recusado);
                thread::park();
            }
            // Recusa definitiva: insistir travaria o resto da fila. 404 é título que a outra pessoa apagou.
            Ok((status @ (400 | 403 | 404 | 409 | 413), corpo)) => {
                if !matches!(status, 404 | 409) {
                    let motivo = corpo["erro"].as_str().unwrap_or("sem motivo");
                    com(&sinc.erro, |e| *e = format!("O servidor recusou uma mudança: {motivo}"));
                }
                if usar(&app.state(), |l| l.descartar(status == 409)).is_err() {
                    thread::park_timeout(Duration::from_secs(10));
                }
                if status == 409 {
                    sinc.geracao.fetch_add(1, SeqCst); // já havia lista lá: ouvir tudo de novo e juntar
                }
                na_tela(&app, "atualizar()");
            }
            _ => {
                thread::park_timeout(Duration::from_secs(espera));
                espera = (espera * 2).min(30);
            }
        }
    }
}

fn escutar(app: AppHandle, servidor: &str) {
    let sinc = app.state::<Sinc>();
    let mut espera = 2;
    loop {
        let geracao = sinc.geracao.load(SeqCst);
        let Some(codigo) = sinc.codigo() else {
            thread::park();
            continue;
        };
        match ouvir(&app, servidor, &codigo, geracao, &mut espera) {
            Ok(()) => {}
            Err(ErroWs::Http(r)) if r.status() == 401 => {
                if geracao == sinc.geracao.load(SeqCst) {
                    mudar_situacao(&app, Situacao::Recusado);
                    thread::park();
                }
            }
            Err(_) => {
                if geracao == sinc.geracao.load(SeqCst) {
                    mudar_situacao(&app, Situacao::SemInternet);
                    thread::park_timeout(Duration::from_secs(espera));
                    espera = (espera * 2).min(30);
                }
            }
        }
    }
}

/// Com o app em segundo plano, o ícone pisca na barra de tarefas.
fn chamar_atencao(app: &AppHandle, n: &Novidades) {
    let perfil = usar(&app.state(), |l| Ok(json!(l.d.perfil))).unwrap_or_default();
    if n.completo || n.eventos.iter().all(|e| e["de"] == perfil) {
        return;
    }
    if let Some(j) = app.get_webview_window("main").filter(|j| !j.is_focused().unwrap_or(true)) {
        let _ = j.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
}

/// Fica nesta função enquanto a conexão durar. `Ok` = trocou de código, comece de novo.
fn ouvir(app: &AppHandle, servidor: &str, codigo: &str, geracao: u64, espera: &mut u64) -> Result<(), ErroWs> {
    let sinc = app.state::<Sinc>();
    let desde = usar(&app.state(), |l| Ok(l.d.versao)).unwrap_or(0);
    // http vira ws e https vira wss.
    let mut pedido = format!("{}/tempo-real?desde={desde}&v=2", servidor.replacen("http", "ws", 1)).into_client_request()?;
    let valor = format!("Bearer {codigo}").parse().map_err(|_| ErroWs::Io(io::ErrorKind::InvalidInput.into()))?;
    pedido.headers_mut().insert("Authorization", valor);
    let (mut ws, _) = tungstenite::connect(pedido)?;
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(SINAL_DE_VIDA))?,
        MaybeTlsStream::NativeTls(s) => s.get_ref().set_read_timeout(Some(SINAL_DE_VIDA))?,
        _ => {}
    }
    let mut esperando_sinal = false;
    loop {
        let lida = ws.read();
        if geracao != sinc.geracao.load(SeqCst) {
            return Ok(());
        }
        match lida {
            Ok(Message::Text(t)) if t.as_str() == "pong" => esperando_sinal = false,
            Ok(Message::Text(t)) => {
                esperando_sinal = false;
                let chegou: Value = serde_json::from_str(t.as_str()).map_err(|e| ErroWs::Io(e.into()))?;
                if chegou.get("eventos").is_some() {
                    let novas = Novidades::deserialize(chegou).map_err(|e| ErroWs::Io(e.into()))?;
                    chamar_atencao(app, &novas);
                    com(&sinc.eventos, |e| juntar_eventos(e, novas));
                    na_tela(app, "verEventos()");
                    continue;
                }
                let aviso = Aviso::deserialize(chegou).map_err(|e| ErroWs::Io(e.into()))?;
                let mudou = usar(&app.state(), |l| l.receber(aviso)).map_err(|e| ErroWs::Io(io::Error::other(e)))?;
                *espera = 2;
                let pronto = usar(&app.state(), |l| Ok(l.liberado)) == Ok(true);
                mudar_situacao(app, if pronto { Situacao::Ligado } else { Situacao::Espera });
                if mudou {
                    na_tela(app, "atualizar()");
                }
                sinc.tem_o_que_enviar();
            }
            Ok(Message::Close(_)) => return Err(ErroWs::ConnectionClosed),
            Ok(_) => {}
            Err(ErroWs::Io(e)) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if esperando_sinal {
                    return Err(ErroWs::ConnectionClosed); // o PC dormiu ou a rede sumiu sem avisar
                }
                ws.send(Message::text("ping"))?;
                esperando_sinal = true;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod testes {
    #[test]
    fn junta_eventos_sem_repetir_e_na_ordem() {
        use super::*;
        let n = |completo, ids: &[u64]| Novidades { completo, eventos: ids.iter().map(|i| json!({ "id": i })).collect() };
        let mut t = None;
        juntar_eventos(&mut t, n(false, &[2]));
        assert!(t.is_none());
        juntar_eventos(&mut t, n(true, &[1, 2]));
        juntar_eventos(&mut t, n(false, &[4])); // a minha, pela resposta do envio
        juntar_eventos(&mut t, n(false, &[3, 4]));
        assert_eq!(t.iter().flatten().map(|e| e["id"].as_u64().unwrap()).collect::<Vec<_>>(), [1, 2, 3, 4]);
        juntar_eventos(&mut t, n(true, &[9]));
        assert_eq!(t.unwrap().len(), 1);
    }

    #[test]
    fn acha_o_codigo_no_que_foi_colado() {
        let c = "maeda-abcde-fghjk-mnpqr-stuvw";
        for colado in [c.to_string(), format!(" {c}\r\n"), format!("maeda: {c}"), format!("rato:  x\r\nmaeda: \"{c}\".")] {
            assert_eq!(super::so_o_codigo(&colado).as_deref(), Some(c), "{colado:?}");
        }
        for ruim in ["", "maeda", "maeda-abcde", &"a".repeat(101)] {
            assert_eq!(super::so_o_codigo(ruim), None);
        }
    }
}
