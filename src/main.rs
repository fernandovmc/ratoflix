#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod catalogo;
mod imdb;
mod sinc;

use imdb::Resultado;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sinc::{Aviso, Mudanca, Sinc};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    thread::{self, Thread},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{http, Manager, State};
use tauri_plugin_updater::UpdaterExt;

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
pub enum Tipo {
    Filme,
    #[serde(rename = "Série")]
    Serie,
    /// Animação japonesa, seja filme ou série.
    Anime,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
enum Status {
    #[serde(rename = "Quero ver")]
    QueroVer,
    Assistindo,
    Visto,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
struct Item {
    #[serde(default)]
    id: u64, // 0 = item novo
    titulo: String,
    tipo: Tipo,
    status: Status,
    // Os apelidos leem listas da versão 2, de antes do Ratoflix.
    #[serde(alias = "nota_fernando")]
    nota_rato: Option<f64>,
    #[serde(alias = "nota_maedinha")]
    nota_maeda: Option<f64>,
    #[serde(default, alias = "comentario_fernando")]
    comentario_rato: String,
    #[serde(default, alias = "comentario_maedinha")]
    comentario_maeda: String,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    ano: Option<u16>,
    #[serde(default)]
    descricao: String,
    /// Em inglês, como vêm do catálogo; a tela traduz.
    #[serde(default)]
    generos: Vec<String>,
    #[serde(default)]
    poster: Option<String>,
    /// Título original, enquanto falta buscar título e descrição em português.
    #[serde(default)]
    traduzir: Option<String>,
}

fn validar(item: &mut Item) -> Result<(), String> {
    item.titulo = item.titulo.trim().to_string();
    if item.titulo.is_empty() {
        return Err("Escreva o título.".into());
    }
    if item.titulo.chars().count() > 200 {
        return Err("O título pode ter até 200 letras.".into());
    }
    if [&item.comentario_rato, &item.comentario_maeda].iter().any(|c| c.chars().count() > 5000) {
        return Err("Cada comentário pode ter até 5000 letras.".into());
    }
    if [item.nota_rato, item.nota_maeda].iter().flatten().any(|n| !(0.0..=10.0).contains(n)) {
        return Err("A nota vai de 0 a 10.".into());
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Perfil {
    Rato,
    Maeda,
}

/// Tudo num arquivo só: a lista e o que falta enviar nunca discordam, nem se a luz cair.
#[derive(Clone, Serialize, Deserialize, PartialEq, Debug, Default)]
struct Dados {
    itens: Vec<Item>,
    /// Até onde este PC já ouviu o servidor. 0 = ainda não ouviu a lista toda.
    #[serde(default)]
    versao: u64,
    #[serde(default)]
    perfil: Option<Perfil>,
    #[serde(default)]
    fila: Vec<Mudanca>,
    /// Os títulos de antes do tipo Anime já foram conferidos.
    #[serde(default)]
    animes_vistos: bool,
}

/// O que vai para o servidor. Pôster e tradução pendente são de cada PC.
const NO_FIO: [&str; 10] = [
    "titulo", "tipo", "status", "nota_rato", "nota_maeda", "comentario_rato", "comentario_maeda", "ano", "descricao", "generos",
];

fn no_fio(item: &Item) -> Map<String, Value> {
    let Ok(Value::Object(mut m)) = serde_json::to_value(item) else { unreachable!("Item é um objeto") };
    m.retain(|k, _| NO_FIO.contains(&k.as_str()));
    m
}

/// Os campos de `depois` que são diferentes dos de `antes`.
fn diferenca(antes: &Item, depois: &Item) -> Map<String, Value> {
    let antes = no_fio(antes);
    no_fio(depois).into_iter().filter(|(k, v)| antes.get(k) != Some(v)).collect()
}

fn com_campos(item: &Item, campos: &Map<String, Value>) -> Result<Item, String> {
    let Ok(Value::Object(mut m)) = serde_json::to_value(item) else { unreachable!("Item é um objeto") };
    m.extend(campos.clone());
    serde_json::from_value(Value::Object(m)).map_err(|e| format!("O servidor mandou algo que esta versão não entende. ({e})"))
}

/// Um título novo vai sem nota nem comentário; o que for da própria pessoa segue numa edição.
fn criar_no_servidor(item: &Item, perfil: Perfil) -> Vec<Mudanca> {
    let mut campos = no_fio(item);
    campos.retain(|k, _| !k.starts_with("nota_") && !k.starts_with("comentario_"));
    campos.insert("id".into(), item.id.into());
    campos.insert("imdb_id".into(), item.imdb_id.clone().into());
    let vazio = Item { nota_rato: None, nota_maeda: None, comentario_rato: String::new(), comentario_maeda: String::new(), ..item.clone() };
    let minhas = so_minhas(diferenca(&vazio, item), perfil);
    let editar = (!minhas.is_empty()).then_some(Mudanca::Editar { id: item.id, campos: minhas });
    std::iter::once(Mudanca::Criar { item: campos }).chain(editar).collect()
}

fn so_minhas(mut campos: Map<String, Value>, perfil: Perfil) -> Map<String, Value> {
    let meu = if perfil == Perfil::Rato { "_rato" } else { "_maeda" };
    campos.retain(|k, _| k.ends_with(meu));
    campos
}

struct Lista {
    pasta: PathBuf,
    d: Dados,
    /// Título que os dois adicionaram ganha o id do servidor; a tela ainda pode usar o antigo.
    apelidos: HashMap<u64, u64>,
    /// Só envia depois de ouvir o servidor, para não atropelar a primeira subida da lista.
    liberado: bool,
    /// Quem completa a lista em segundo plano dorme até ela mudar.
    vigias: Vec<Thread>,
}

impl Lista {
    fn abrir(pasta: PathBuf) -> Result<Self, String> {
        let arquivo = pasta.join("filmes.json");
        let ler = || -> io::Result<Dados> {
            fs::create_dir_all(pasta.join("posters"))?;
            match fs::read(&arquivo) {
                Ok(b) => Ok(match serde_json::from_slice(&b)? {
                    lista @ Value::Array(_) => Dados { itens: serde_json::from_value(lista)?, ..Dados::default() }, // antes da sincronização
                    dados => serde_json::from_value(dados)?,
                }),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Dados::default()),
                Err(e) => Err(e),
            }
        };
        // Arquivo estragado vira erro, nunca lista vazia: senão o próximo salvar apagaria tudo.
        let d = ler().map_err(|e| format!("Não consegui ler {}. Nada foi alterado. ({e})", arquivo.display()))?;
        Ok(Self { pasta, d, apelidos: HashMap::new(), liberado: false, vigias: vec![] })
    }

    /// Escreve ao lado e troca de nome, e só então muda a memória.
    fn gravar(&mut self, d: Dados) -> Result<(), String> {
        let gravar = || -> io::Result<()> {
            let tmp = self.pasta.join("filmes.tmp");
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(&d)?)?;
            f.sync_all()?;
            drop(f);
            fs::rename(tmp, self.pasta.join("filmes.json"))
        };
        gravar().map_err(|e| format!("Não consegui gravar no disco. Nada foi alterado. ({e})"))?;
        self.d = d;
        self.vigias.iter().for_each(Thread::unpark);
        Ok(())
    }

    /// Mudança feita neste PC: grava a lista e, se houver perfil, o que falta enviar.
    fn trocar(&mut self, itens: Vec<Item>, mudancas: Vec<Mudanca>) -> Result<(), String> {
        let mut d = Dados { itens, ..self.d.clone() };
        if d.perfil.is_some() {
            d.fila.extend(mudancas);
        }
        self.gravar(d)
    }

    fn id_atual(&self, id: u64) -> u64 {
        self.apelidos.get(&id).copied().unwrap_or(id)
    }

    fn mexer(&mut self, id: u64, f: impl FnOnce(&mut Item)) -> Result<Option<Item>, String> {
        let id = self.id_atual(id);
        let mut novos = self.d.itens.clone();
        let Some(i) = novos.iter_mut().find(|i| i.id == id) else { return Ok(None) };
        let antes = i.clone();
        f(i);
        let depois = i.clone();
        if antes != depois {
            let campos = diferenca(&antes, &depois);
            let mudancas = if campos.is_empty() { vec![] } else { vec![Mudanca::Editar { id, campos }] };
            self.trocar(novos, mudancas)?;
        }
        Ok(Some(depois))
    }

    fn criar(&mut self, mut item: Item) -> Result<Item, String> {
        validar(&mut item)?;
        // Microssegundos: dois PCs dificilmente sorteiam o mesmo, e a ordem continua sendo a de chegada.
        let agora = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64);
        item.id = agora.max(self.d.itens.iter().map(|i| i.id).max().unwrap_or(0) + 1);
        let mut novos = self.d.itens.clone();
        novos.push(item.clone());
        let mudancas = self.d.perfil.map(|p| criar_no_servidor(&item, p)).unwrap_or_default();
        self.trocar(novos, mudancas)?;
        Ok(item)
    }

    /// `antes` é o que a tela mostrava: só vale o que a pessoa mudou de lá para cá.
    fn salvar(&mut self, mut item: Item, antes: Option<Item>) -> Result<Item, String> {
        if item.id == 0 {
            (item.imdb_id, item.ano, item.poster, item.traduzir) = (None, None, None, None);
            item.descricao.clear();
            item.generos.clear();
            return self.criar(item);
        }
        validar(&mut item)?;
        let id = self.id_atual(item.id);
        let atual = self.d.itens.iter().find(|i| i.id == id).ok_or("Esse título não está mais na lista.")?;
        // O que veio do IMDb não é editável pela tela.
        const DA_TELA: [&str; 7] = ["titulo", "tipo", "status", "nota_rato", "nota_maeda", "comentario_rato", "comentario_maeda"];
        let mut campos = diferenca(antes.as_ref().unwrap_or(atual), &item);
        campos.retain(|k, _| DA_TELA.contains(&k.as_str()));
        if let Some(p) = self.d.perfil {
            let dos_dois = |k: &str| !k.starts_with("nota_") && !k.starts_with("comentario_");
            let minhas = so_minhas(campos.clone(), p);
            if campos.keys().any(|k| !dos_dois(k) && !minhas.contains_key(k)) {
                return Err("Cada um muda só a própria nota e o próprio comentário.".into());
            }
        }
        let novo = com_campos(atual, &campos)?;
        self.mexer(id, |i| *i = novo).map(|i| i.expect("acabou de ser achado"))
    }

    fn apagar(&mut self, id: u64) -> Result<(), String> {
        let id = self.id_atual(id);
        let Some(item) = self.d.itens.iter().find(|i| i.id == id).cloned() else { return Ok(()) };
        self.trocar(self.d.itens.iter().filter(|i| i.id != id).cloned().collect(), vec![Mudanca::Apagar { id }])?;
        self.apagar_poster(&item);
        Ok(())
    }

    fn apagar_poster(&self, item: &Item) {
        if let Some(imdb) = &item.imdb_id {
            let _ = fs::remove_file(caminho_poster(&self.pasta, imdb));
        }
    }

    /// Aplica o português que chegou depois, sem mexer em título que a pessoa corrigiu.
    fn traduzir(&mut self, id: u64, titulo: Option<String>, descricao: String) -> Result<(), String> {
        self.mexer(id, |i| {
            let original = i.traduzir.take();
            if let Some(t) = titulo.filter(|_| original.as_ref() == Some(&i.titulo)) {
                i.titulo = t;
            }
            if !descricao.is_empty() {
                i.descricao = descricao;
            }
        })
        .map(|_| ())
    }

    fn checar_repetido(&self, imdb_id: &str) -> Result<(), String> {
        match self.d.itens.iter().find(|i| i.imdb_id.as_deref() == Some(imdb_id)) {
            Some(i) => Err(format!("\"{}\" já está na lista.", i.titulo)),
            None => Ok(()),
        }
    }

    // ---- Sincronização ----

    fn pode_entrar(&self, perfil: Perfil) -> Result<(), String> {
        if self.d.perfil.is_some_and(|p| p != perfil) && !self.d.fila.is_empty() {
            return Err("Ainda há mudanças do outro perfil para enviar. Espere a conexão voltar.".into());
        }
        Ok(())
    }

    fn entrar(&mut self, perfil: Perfil) -> Result<(), String> {
        let fila = if self.d.perfil == Some(perfil) { self.d.fila.clone() } else { vec![] };
        let arquivo = self.pasta.join("filmes.json");
        if self.d.perfil.is_none() && arquivo.exists() {
            fs::copy(&arquivo, self.pasta.join("filmes-antes-de-conectar.json"))
                .map_err(|e| format!("Não consegui fazer a cópia de segurança. Nada foi alterado. ({e})"))?;
        }
        self.liberado = false;
        self.gravar(Dados { perfil: Some(perfil), versao: 0, fila, ..self.d.clone() })
    }

    fn sair(&mut self) -> Result<(), String> {
        if !self.d.fila.is_empty() {
            return Err("Ainda há mudanças para enviar. Espere a conexão voltar para não perder nada.".into());
        }
        self.liberado = false;
        self.gravar(Dados { perfil: None, versao: 0, ..self.d.clone() })
    }

    fn proxima(&self) -> Option<Mudanca> {
        self.d.fila.first().filter(|_| self.liberado && self.d.perfil.is_some()).cloned()
    }

    /// Junta o que chegou do servidor com o que ainda não foi enviado. Devolve se a lista mudou.
    fn receber(&mut self, aviso: Aviso) -> Result<bool, String> {
        let Some(perfil) = self.d.perfil else { return Ok(false) };
        if aviso.completo && aviso.versao == 0 {
            // Servidor vazio: quem tem a lista de sempre, com as notas dos dois, é o rato.
            if perfil == Perfil::Maeda {
                self.liberado = false;
                return Ok(false);
            }
            let itens: Vec<_> = self
                .d
                .itens
                .iter()
                .map(|i| {
                    let mut m = no_fio(i);
                    m.insert("id".into(), i.id.into());
                    m.insert("imdb_id".into(), i.imdb_id.clone().into());
                    m
                })
                .collect();
            let fila = if itens.is_empty() { vec![] } else { vec![Mudanca::Importar { itens }] };
            self.gravar(Dados { versao: 0, fila, ..self.d.clone() })?;
            self.liberado = true;
            return Ok(false);
        }

        let mut d = self.d.clone();
        let (mut sairam, mut trocados) = (vec![], vec![]);
        for linha in &aviso.itens {
            let id = linha["id"].as_u64().ok_or("O servidor mandou um título sem id.")?;
            if linha["apagado"] == true {
                if let Some(k) = d.itens.iter().position(|i| i.id == id) {
                    sairam.push(d.itens.remove(k));
                }
                continue;
            }
            let mut novo: Item = serde_json::from_value(linha.clone())
                .map_err(|e| format!("O servidor mandou algo que esta versão não entende. ({e})"))?;
            let igual = |i: &Item| i.id == id || (i.imdb_id.is_some() && i.imdb_id == novo.imdb_id);
            match d.itens.iter().position(igual) {
                Some(k) => {
                    let meu = &d.itens[k];
                    if meu.id != id {
                        trocados.push((meu.id, id));
                    }
                    if aviso.completo {
                        // Primeira conversa: nota minha que o servidor não tem sobe; no resto vale o servidor.
                        let mut campos = so_minhas(diferenca(&novo, meu), perfil);
                        let la = no_fio(&novo);
                        campos.retain(|k, _| la[k].is_null() || la[k] == "");
                        if !campos.is_empty() {
                            d.fila.push(Mudanca::Editar { id, campos });
                        }
                    }
                    (novo.poster, novo.traduzir) = (meu.poster.clone(), meu.traduzir.clone());
                    d.itens[k] = novo;
                }
                None => d.itens.push(novo),
            }
        }
        for &(de, para) in &trocados {
            trocar_id(&mut d, de, para);
        }
        if aviso.completo {
            // O que só existe aqui também sobe.
            let la: HashSet<u64> = aviso.itens.iter().filter_map(|l| l["id"].as_u64()).collect();
            let na_fila: HashSet<u64> = d
                .fila
                .iter()
                .filter_map(|m| if let Mudanca::Criar { item } = m { item["id"].as_u64() } else { None })
                .collect();
            for i in d.itens.iter().filter(|i| !la.contains(&i.id) && !na_fila.contains(&i.id)) {
                d.fila.extend(criar_no_servidor(i, perfil));
            }
        }
        // O que foi feito aqui e ainda não chegou lá continua valendo na tela.
        for m in &d.fila {
            match m {
                Mudanca::Editar { id, campos } => {
                    if let Some(i) = d.itens.iter_mut().find(|i| i.id == *id) {
                        *i = com_campos(i, campos)?;
                    }
                }
                Mudanca::Apagar { id } => {
                    if let Some(k) = d.itens.iter().position(|i| i.id == *id) {
                        sairam.push(d.itens.remove(k));
                    }
                }
                Mudanca::Criar { .. } | Mudanca::Importar { .. } | Mudanca::Dizer { .. } => {}
            }
        }
        d.versao = aviso.versao;
        let mudou = d.itens != self.d.itens;
        self.gravar(d)?;
        self.apelidos.extend(trocados);
        self.liberado = true;
        for i in &sairam {
            // Quem apagou e adicionou de novo ainda usa o pôster.
            if !self.d.itens.iter().any(|j| j.imdb_id == i.imdb_id) {
                self.apagar_poster(i);
            }
        }
        Ok(mudou)
    }

    /// O servidor aceitou a primeira da fila.
    fn confirmar(&mut self, resposta: &Value) -> Result<(), String> {
        let mut d = self.d.clone();
        if d.fila.is_empty() {
            return Ok(());
        }
        let mut troca = None;
        if let Mudanca::Criar { item } = d.fila.remove(0) {
            // Se o título já estava lá, passa a usar o id de lá. O conteúdo chega pelo aviso.
            if let (Some(de), Some(para)) = (item["id"].as_u64(), resposta["item"]["id"].as_u64()) {
                if de != para {
                    trocar_id(&mut d, de, para);
                    troca = Some((de, para));
                }
            }
        }
        self.gravar(d)?;
        self.apelidos.extend(troca);
        Ok(())
    }

    /// A conversa passa pela mesma fila: sem internet, a mensagem espera e vai depois.
    fn dizer(&mut self, texto: &str) -> Result<(), String> {
        let perfil = self.d.perfil.ok_or("Entre com o seu código para conversar.")?;
        let texto = texto.trim();
        if texto.is_empty() || texto.chars().count() > 2000 {
            return Err("A mensagem pode ter até 2000 letras.".into());
        }
        let agora = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let mudanca = Mudanca::Dizer { uid: format!("{perfil:?}-{agora}"), texto: texto.into() };
        self.trocar(self.d.itens.clone(), vec![mudanca])
    }

    fn descartar(&mut self, ouvir_tudo: bool) -> Result<(), String> {
        let mut d = self.d.clone();
        if !d.fila.is_empty() {
            d.fila.remove(0);
        }
        if ouvir_tudo {
            d.versao = 0;
        }
        self.gravar(d)
    }
}

/// Passa título e fila para o id do servidor, sem deixar dois iguais na lista.
fn trocar_id(d: &mut Dados, de: u64, para: u64) {
    if d.itens.iter().any(|i| i.id == para) {
        d.itens.retain(|i| i.id != de);
    }
    for i in d.itens.iter_mut().filter(|i| i.id == de) {
        i.id = para;
    }
    for m in &mut d.fila {
        match m {
            Mudanca::Editar { id, .. } | Mudanca::Apagar { id } if *id == de => *id = para,
            Mudanca::Criar { item } if item["id"] == de => {
                item.insert("id".into(), para.into());
            }
            _ => {}
        }
    }
}

/// Copia a lista de quando ela morava ao lado do programa. O original fica como está.
fn trazer_lista_antiga(antiga: &Path, nova: &Path) -> io::Result<()> {
    if nova.join("filmes.json").try_exists()? || !antiga.join("filmes.json").try_exists()? {
        return Ok(());
    }
    fs::create_dir_all(nova.join("posters"))?;
    if antiga.join("posters").is_dir() {
        for foto in fs::read_dir(antiga.join("posters"))? {
            let foto = foto?;
            fs::copy(foto.path(), nova.join("posters").join(foto.file_name()))?;
        }
    }
    // A lista vai por último e de uma vez: se algo falhar antes, a próxima abertura recomeça.
    fs::copy(antiga.join("filmes.json"), nova.join("filmes.tmp"))?;
    fs::rename(nova.join("filmes.tmp"), nova.join("filmes.json"))
}

fn abrir_lista(antiga: Option<PathBuf>, nova: &Path) -> Result<Lista, String> {
    if let Some(antiga) = antiga {
        trazer_lista_antiga(&antiga, nova)
            .map_err(|e| format!("Não consegui trazer a lista de {}. Nada foi alterado. ({e})", antiga.display()))?;
    }
    Lista::abrir(nova.to_path_buf())
}

/// O "?imdb" separa as capas novas das que vinham do site do catálogo, e fura o cache da tela.
fn endereco_poster(imdb_id: &str) -> String {
    format!("http://poster.localhost/{imdb_id}?imdb")
}

fn caminho_poster(pasta: &Path, imdb_id: &str) -> PathBuf {
    pasta.join("posters").join(format!("{imdb_id}.jpg"))
}

type Estado<'a> = State<'a, Mutex<Result<Lista, String>>>;

fn usar<T>(estado: &Estado, f: impl FnOnce(&mut Lista) -> Result<T, String>) -> Result<T, String> {
    match &mut *estado.lock().unwrap_or_else(|e| e.into_inner()) {
        Ok(lista) => f(lista),
        Err(e) => Err(e.clone()),
    }
}

#[tauri::command(async)]
fn listar(estado: Estado) -> Result<Vec<Item>, String> {
    usar(&estado, |l| Ok(l.d.itens.clone()))
}

#[tauri::command(async)]
fn salvar(estado: Estado, sinc: State<Sinc>, item: Item, antes: Option<Item>) -> Result<Item, String> {
    let salvo = usar(&estado, |l| l.salvar(item, antes))?;
    sinc.tem_o_que_enviar();
    Ok(salvo)
}

#[tauri::command(async)]
fn apagar(estado: Estado, sinc: State<Sinc>, id: u64) -> Result<(), String> {
    usar(&estado, |l| l.apagar(id))?;
    sinc.tem_o_que_enviar();
    Ok(())
}

#[tauri::command(async)]
fn dizer(estado: Estado, sinc: State<Sinc>, texto: String) -> Result<(), String> {
    usar(&estado, |l| l.dizer(&texto))?;
    sinc.tem_o_que_enviar();
    Ok(())
}

#[tauri::command(async)]
fn buscar(texto: String) -> Result<Vec<Resultado>, String> {
    imdb::buscar(&texto)
}

#[tauri::command(async)]
fn catalogo(filtro: catalogo::Filtro, hoje: String, parte: u16) -> Result<catalogo::Parte, String> {
    catalogo::catalogo(&filtro, &hoje, parte)
}

#[tauri::command(async)]
fn detalhes(id: String, tipo: Tipo) -> Result<Option<Resultado>, String> {
    catalogo::detalhes(&id, tipo)
}

#[tauri::command(async)]
fn parecidos(id: String, tipo: Tipo, hoje: String) -> Result<Vec<Resultado>, String> {
    catalogo::parecidos(&id, tipo, &hoje)
}

#[tauri::command(async)]
fn adicionar(estado: Estado, sinc: State<Sinc>, resultado: Resultado, status: Status) -> Result<Item, String> {
    let id = resultado.imdb_id;
    if !imdb::id_valido(&id) {
        return Err("Título inválido.".into());
    }
    let pasta = usar(&estado, |l| l.checar_repetido(&id).map(|()| l.pasta.clone()))?;
    // Internet fora da trava. Sem pôster ou descrição, o título entra mesmo assim.
    let (foto, detalhes, portugues) = std::thread::scope(|s| {
        let foto = s.spawn(|| imdb::capa(&id));
        let detalhes = s.spawn(|| catalogo::detalhes(&id, resultado.tipo));
        let portugues = imdb::portugues(&id);
        (foto.join().ok().flatten(), detalhes.join().ok().and_then(Result::ok).flatten(), portugues)
    });
    let tipo = detalhes.as_ref().map_or(resultado.tipo, |d| d.tipo); // a busca não sabe o que é anime
    let (ingles, generos) = detalhes.map(|d| (d.descricao, d.generos)).unwrap_or_default();
    let traduzir = portugues.is_err().then(|| resultado.titulo.clone());
    let (titulo, descricao) = portugues.unwrap_or_default();
    let novo = usar(&estado, |l| {
        l.checar_repetido(&id)?;
        let poster = foto
            .and_then(|f| fs::write(caminho_poster(&pasta, &id), f).ok())
            .map(|()| endereco_poster(&id));
        l.criar(Item {
            id: 0,
            titulo: titulo.unwrap_or(resultado.titulo),
            tipo,
            status,
            nota_rato: None,
            nota_maeda: None,
            comentario_rato: String::new(),
            comentario_maeda: String::new(),
            ano: resultado.ano,
            descricao: if descricao.is_empty() { ingles } else { descricao },
            generos,
            poster,
            traduzir,
            imdb_id: Some(id),
        })
    })?;
    sinc.tem_o_que_enviar();
    Ok(novo)
}

/// Acorda esta linha de execução a cada mudança na lista.
fn vigiar(estado: &Estado) {
    let _ = usar(estado, |l| Ok(l.vigias.push(thread::current())));
}

/// Põe o gênero em quem entrou sem ele, um por vez. Quem o catálogo não conhece só é tentado de novo na próxima abertura.
fn completar_generos(app: tauri::AppHandle) {
    let estado: Estado = app.state();
    let mut tentados = HashSet::new();
    vigiar(&estado);
    achar_animes(&app, &estado);
    loop {
        let falta = usar(&estado, |l| {
            Ok(l.d.itens.iter().find(|i| i.generos.is_empty() && i.imdb_id.is_some() && !tentados.contains(&i.id)).cloned())
        });
        let Ok(Some(Item { id, tipo, imdb_id: Some(imdb), .. })) = falta else {
            thread::park();
            continue;
        };
        thread::sleep(Duration::from_secs(2));
        match catalogo::detalhes(&imdb, tipo) {
            Ok(d) => {
                tentados.insert(id);
                let Some(d) = d.filter(|d| !d.generos.is_empty()) else { continue };
                if usar(&estado, |l| l.mexer(id, |i| (i.generos, i.tipo) = (d.generos, d.tipo))).is_ok() {
                    app.state::<Sinc>().tem_o_que_enviar();
                    if let Some(j) = app.get_webview_window("main") {
                        let _ = j.eval("atualizar()");
                    }
                }
            }
            Err(_) => std::thread::sleep(Duration::from_secs(30)),
        }
    }
}

/// Passa para Anime o que entrou como filme ou série antes de esse tipo existir. Só uma vez, para
/// respeitar quem corrigir à mão depois, e só no PC do rato, para os dois não disputarem.
fn achar_animes(app: &tauri::AppHandle, estado: &Estado) {
    let conferir = usar(estado, |l| {
        let precisa = !l.d.animes_vistos && l.d.perfil != Some(Perfil::Maeda);
        let animacao = |i: &&Item| i.tipo != Tipo::Anime && i.generos.iter().any(|g| g == "Animation");
        Ok(precisa.then(|| l.d.itens.iter().filter(animacao).filter_map(|i| Some((i.id, i.tipo, i.imdb_id.clone()?))).collect::<Vec<_>>()))
    });
    let Ok(Some(lista)) = conferir else { return };
    let mut falhou = false;
    for (id, tipo, imdb) in lista {
        thread::sleep(Duration::from_millis(300));
        match catalogo::detalhes(&imdb, tipo) {
            Ok(Some(d)) if d.tipo == Tipo::Anime => falhou |= usar(estado, |l| l.mexer(id, |i| i.tipo = Tipo::Anime)).is_err(),
            Ok(_) => {}
            Err(_) => falhou = true, // sem internet: na próxima abertura tenta de novo
        }
    }
    if !falhou {
        let _ = usar(estado, |l| l.gravar(Dados { animes_vistos: true, ..l.d.clone() }));
    }
    app.state::<Sinc>().tem_o_que_enviar();
    if let Some(j) = app.get_webview_window("main") {
        let _ = j.eval("atualizar()");
    }
}

/// Completa aos poucos os títulos que entraram sem o português.
fn traduzir_pendentes(app: tauri::AppHandle) {
    let estado: Estado = app.state();
    vigiar(&estado);
    loop {
        let pendente = usar(&estado, |l| Ok(l.d.itens.iter().find(|i| i.traduzir.is_some()).cloned()));
        let Ok(Some(Item { id, imdb_id: Some(imdb), .. })) = pendente else {
            thread::park();
            continue;
        };
        thread::sleep(Duration::from_secs(5));
        match imdb::portugues(&imdb) {
            Ok((titulo, descricao)) => {
                if usar(&estado, |l| l.traduzir(id, titulo, descricao)).is_ok() {
                    app.state::<Sinc>().tem_o_que_enviar();
                    if let Some(j) = app.get_webview_window("main") {
                        let _ = j.eval("atualizar()");
                    }
                }
            }
            Err(_) => std::thread::sleep(Duration::from_secs(30)), // a Wikipédia pede uns 20 s
        }
    }
}

/// Baixa a capa do que a outra pessoa adicionou e troca as que não vieram do IMDb.
fn baixar_posters(app: tauri::AppHandle) {
    let estado: Estado = app.state();
    let mut tentados = HashSet::new();
    vigiar(&estado);
    loop {
        let falta = usar(&estado, |l| {
            let i = l.d.itens.iter().find(|i| {
                !tentados.contains(&i.id) && i.imdb_id.as_ref().is_some_and(|t| i.poster.as_ref() != Some(&endereco_poster(t)))
            });
            Ok(i.map(|i| (i.id, i.imdb_id.clone().unwrap_or_default(), l.pasta.clone())))
        });
        let Ok(Some((id, imdb, pasta))) = falta else {
            thread::park();
            continue;
        };
        tentados.insert(id);
        if !imdb::id_valido(&imdb) {
            continue;
        }
        let foto = imdb::capa(&imdb);
        if foto.is_some_and(|f| fs::write(caminho_poster(&pasta, &imdb), f).is_ok())
            && usar(&estado, |l| l.mexer(id, |i| i.poster = Some(endereco_poster(&imdb)))).is_ok()
        {
            if let Some(j) = app.get_webview_window("main") {
                let _ = j.eval("atualizar()");
            }
        }
    }
}

/// Versão nova publicada, se houver. Sem internet não é erro: a tela pergunta de novo depois.
#[tauri::command]
async fn novidade(app: tauri::AppHandle) -> Option<String> {
    app.updater().ok()?.check().await.ok()?.map(|n| n.version)
}

/// Baixa, confere a assinatura, instala e reabre. Quando dá certo, o app fecha aqui.
#[tauri::command]
async fn atualizar(app: tauri::AppHandle) -> Result<(), String> {
    let falhou = |_| "Não deu para baixar a atualização. Confira a internet e tente de novo.".to_string();
    match app.updater().map_err(falhou)?.check().await.map_err(falhou)? {
        Some(nova) => nova.download_and_install(|_, _| {}, || {}).await.map_err(falhou),
        None => Err("Você já está na versão mais nova.".into()),
    }
}

fn main() {
    let contexto = tauri::generate_context!();
    let ao_lado = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.join("dados")));
    // Fora da pasta do programa: atualizar ou reinstalar não encosta na lista.
    let pasta = PathBuf::from(std::env::var_os("APPDATA").expect("o Windows sempre define APPDATA"))
        .join(&contexto.config().identifier);
    let lista = abrir_lista(ao_lado, &pasta);
    let posters = pasta;

    tauri::Builder::default()
        // Uma janela só: duas cópias abertas gravariam uma por cima da outra.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(j) = app.get_webview_window("main") {
                let _ = j.unminimize();
                let _ = j.set_focus();
            }
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Mutex::new(lista))
        .manage(Sinc::default())
        .register_uri_scheme_protocol("poster", move |_, req| {
            let id = req.uri().path().trim_start_matches('/');
            let foto = imdb::id_valido(id).then(|| fs::read(caminho_poster(&posters, id)).ok()).flatten();
            http::Response::builder()
                .status(if foto.is_some() { 200 } else { 404 })
                .header("Content-Type", "image/jpeg")
                .header("Cache-Control", if foto.is_some() { "max-age=31536000, immutable" } else { "no-store" })
                .body(foto.unwrap_or_default())
                .expect("resposta fixa")
        })
        .invoke_handler(tauri::generate_handler![listar, salvar, apagar, buscar, adicionar, catalogo, detalhes, parecidos, dizer, sinc::eventos, sinc::conexao, sinc::conectar, sinc::desconectar, novidade, atualizar])
        .setup(|app| {
            sinc::iniciar(app.handle());
            let (a, b, c) = (app.handle().clone(), app.handle().clone(), app.handle().clone());
            std::thread::spawn(move || traduzir_pendentes(a));
            std::thread::spawn(move || completar_generos(b));
            std::thread::spawn(move || baixar_posters(c));
            Ok(())
        })
        .run(contexto)
        .expect("a janela não abriu");
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn salva_edita_apaga_e_nao_perde_dados() {
        let pasta = std::env::temp_dir().join(format!("filmes-teste-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pasta);
        let mut l = Lista::abrir(pasta.clone()).unwrap();
        // Formato da versão antiga, sem os campos do IMDb.
        let item: Item = serde_json::from_str(
            r#"{"titulo":" Pão ","tipo":"Série","status":"Quero ver","nota_rato":null,"nota_maeda":8.5}"#,
        )
        .unwrap();

        let a = l.salvar(item.clone(), None).unwrap();
        let b = l.criar(Item { imdb_id: Some("tt12345".into()), descricao: "d".into(), ..item.clone() }).unwrap();
        assert_ne!(a.id, b.id);
        assert_eq!(a.titulo, "Pão");
        assert!(l.checar_repetido("tt12345").is_err() && l.checar_repetido("tt54321").is_ok());

        // Editar mantém o que veio do IMDb, mesmo que a tela mande vazio.
        let b2 = l.salvar(Item { id: b.id, nota_rato: Some(10.0), ..item.clone() }, None).unwrap();
        assert_eq!((b2.imdb_id, b2.descricao, b2.nota_rato), (b.imdb_id, b.descricao, Some(10.0)));
        assert_eq!(Lista::abrir(pasta.clone()).unwrap().d.itens, l.d.itens);

        assert!(l.salvar(Item { id: a.id, nota_rato: Some(10.5), ..item.clone() }, None).is_err());
        assert!(l.salvar(Item { id: a.id, titulo: "  ".into(), ..item.clone() }, None).is_err());
        assert!(l.salvar(Item { id: 42, ..item.clone() }, None).is_err());

        // Português atrasado: troca o título original, mas respeita o corrigido à mão.
        let pend = Item { titulo: "City".into(), traduzir: Some("City".into()), ..item.clone() };
        let (c, d) = (l.criar(pend.clone()).unwrap().id, l.criar(pend.clone()).unwrap().id);
        l.salvar(Item { id: d, titulo: "Meu nome".into(), ..item.clone() }, None).unwrap();
        for id in [c, d] {
            l.traduzir(id, Some("Cidade".into()), "desc".into()).unwrap();
        }
        let v: Vec<_> = l.d.itens[2..].iter().map(|i| (i.titulo.as_str(), i.descricao.as_str(), i.traduzir.is_none())).collect();
        assert_eq!(v, [("Cidade", "desc", true), ("Meu nome", "desc", true)]);
        l.apagar(c).unwrap();
        l.apagar(d).unwrap();

        let foto = caminho_poster(&pasta, "tt12345");
        fs::write(&foto, "x").unwrap();
        l.apagar(b.id).unwrap();
        assert!(!foto.exists());
        assert_eq!(Lista::abrir(pasta.clone()).unwrap().d.itens.len(), 1);

        // Mudança para o Ratoflix: nomes antigos viram os novos, o original não muda e só acontece uma vez.
        let (velha, nova) = (pasta.join("velha"), pasta.join("nova"));
        fs::create_dir_all(velha.join("posters")).unwrap();
        fs::write(velha.join("posters/tt12345.jpg"), "foto").unwrap();
        let antigo = r#"[{"id":7,"titulo":"A","tipo":"Filme","status":"Visto","nota_fernando":9.5,"nota_maedinha":8.0,"comentario_fernando":"x","comentario_maedinha":"y"}]"#;
        fs::write(velha.join("filmes.json"), antigo).unwrap();
        let mut m = abrir_lista(Some(velha.clone()), &nova).unwrap();
        let i = m.d.itens[0].clone();
        assert_eq!((i.id, i.nota_rato, i.nota_maeda), (7, Some(9.5), Some(8.0)));
        assert_eq!((i.comentario_rato.as_str(), i.comentario_maeda.as_str()), ("x", "y"));
        assert!(caminho_poster(&nova, "tt12345").exists());
        m.salvar(Item { nota_rato: Some(3.0), ..i }, None).unwrap();
        assert!(!fs::read_to_string(nova.join("filmes.json")).unwrap().contains("fernando"));
        assert_eq!(abrir_lista(Some(velha.clone()), &nova).unwrap().d.itens[0].nota_rato, Some(3.0));
        assert_eq!(fs::read_to_string(velha.join("filmes.json")).unwrap(), antigo);

        fs::write(pasta.join("filmes.json"), "{quebrado").unwrap();
        assert!(Lista::abrir(pasta.clone()).is_err());
        fs::remove_dir_all(&pasta).unwrap();
    }

    fn aviso(versao: u64, completo: bool, itens: Value) -> Aviso {
        serde_json::from_value(serde_json::json!({"versao": versao, "completo": completo, "itens": itens})).unwrap()
    }

    #[test]
    fn junta_o_servidor_com_o_que_foi_feito_aqui() {
        use serde_json::json;
        let pasta = std::env::temp_dir().join(format!("ratoflix-sinc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&pasta);
        let mut l = Lista::abrir(pasta.clone()).unwrap();
        let base = json!({"titulo": "A", "tipo": "Filme", "status": "Quero ver", "nota_rato": null, "nota_maeda": null});
        let item: Item = serde_json::from_value(base.clone()).unwrap();
        let linha = |mais: Value| { let mut b = base.clone(); b.as_object_mut().unwrap().extend(mais.as_object().unwrap().clone()); b };
        let a = l.salvar(Item { nota_rato: Some(8.0), nota_maeda: Some(9.0), ..item.clone() }, None).unwrap();
        assert!(l.d.fila.is_empty()); // sem perfil, nada a enviar

        // Maeda com o servidor vazio espera; o rato sobe tudo, com as notas dos dois.
        l.entrar(Perfil::Maeda).unwrap();
        l.receber(aviso(0, true, json!([]))).unwrap();
        assert!(!l.liberado && l.d.fila.is_empty());
        l.entrar(Perfil::Rato).unwrap();
        l.receber(aviso(0, true, json!([]))).unwrap();
        let Some(Mudanca::Importar { itens }) = l.proxima() else { panic!("devia importar") };
        assert_eq!((itens[0]["nota_rato"].as_f64(), itens[0]["nota_maeda"].as_f64()), (Some(8.0), Some(9.0)));
        l.confirmar(&json!({"importados": 1})).unwrap();
        l.receber(aviso(1, false, json!([linha(json!({"id": a.id, "nota_rato": 8, "nota_maeda": 9}))]))).unwrap();
        assert!(l.d.fila.is_empty() && l.d.versao == 1 && l.d.itens.len() == 1);

        // Tela velha não desfaz o que a maeda mudou, e um não mexe na nota do outro.
        let na_tela = l.d.itens[0].clone();
        l.receber(aviso(2, false, json!([linha(json!({"id": a.id, "nota_rato": 8, "nota_maeda": 3, "status": "Visto"}))]))).unwrap();
        l.salvar(Item { comentario_rato: "oi".into(), ..na_tela.clone() }, Some(na_tela.clone())).unwrap();
        let i = &l.d.itens[0];
        assert_eq!((i.nota_maeda, i.status, i.comentario_rato.as_str()), (Some(3.0), Status::Visto, "oi"));
        assert!(l.salvar(Item { nota_maeda: Some(1.0), ..na_tela.clone() }, Some(na_tela)).is_err());
        assert_eq!(l.d.fila.len(), 1);

        // Aviso antigo não apaga o que ainda não foi enviado, nem depois de reabrir o app.
        let mut l = Lista::abrir(pasta.clone()).unwrap();
        l.receber(aviso(3, false, json!([linha(json!({"id": a.id, "nota_rato": 8, "nota_maeda": 4}))]))).unwrap();
        assert_eq!((l.d.itens[0].comentario_rato.as_str(), l.d.itens[0].nota_maeda), ("oi", Some(4.0)));
        l.confirmar(&json!({})).unwrap();

        // Os dois adicionaram o mesmo título: fica um só, com o id do servidor e a minha nota.
        let b = l.criar(Item { imdb_id: Some("tt77777".into()), ..item.clone() }).unwrap();
        l.salvar(Item { nota_rato: Some(7.0), ..b.clone() }, Some(b.clone())).unwrap();
        l.receber(aviso(4, false, json!([linha(json!({"id": 55, "imdb_id": "tt77777", "nota_maeda": 6}))]))).unwrap();
        let v: Vec<_> = l.d.itens.iter().filter(|i| i.imdb_id.is_some()).map(|i| (i.id, i.nota_rato, i.nota_maeda)).collect();
        assert_eq!(v, [(55, Some(7.0), Some(6.0))]);
        l.confirmar(&json!({"item": {"id": 55}})).unwrap();
        assert!(matches!(l.proxima(), Some(Mudanca::Editar { id: 55, .. })));
        l.confirmar(&json!({})).unwrap();
        l.salvar(Item { status: Status::Visto, ..b.clone() }, Some(b.clone())).unwrap(); // a tela ainda usa o id velho
        l.confirmar(&json!({})).unwrap();
        // O mesmo, mas descobrindo pela resposta.
        let c = l.criar(Item { imdb_id: Some("tt88888".into()), ..item.clone() }).unwrap();
        l.apagar(c.id).unwrap();
        l.confirmar(&json!({"item": {"id": 66}})).unwrap();
        assert_eq!(l.proxima(), Some(Mudanca::Apagar { id: 66 }));
        assert!(l.sair().is_err()); // com fila, não sai
        l.confirmar(&json!({})).unwrap();

        // Apagado lá some aqui. Depois de sair e entrar, só sobe o que falta lá.
        l.receber(aviso(9, false, json!([{"id": 55, "apagado": true}]))).unwrap();
        assert_eq!(l.d.itens.len(), 1);
        l.sair().unwrap();
        let so_aqui = l.salvar(Item { titulo: "Só aqui".into(), nota_rato: Some(5.0), nota_maeda: Some(5.0), ..item.clone() }, None).unwrap();
        l.entrar(Perfil::Rato).unwrap();
        l.receber(aviso(9, true, json!([linha(json!({"id": a.id, "nota_rato": 2}))]))).unwrap();
        assert_eq!(l.d.itens.iter().find(|i| i.id == a.id).unwrap().nota_rato, Some(2.0));
        assert_eq!(l.d.fila.len(), 3, "{:?}", l.d.fila); // comentário do rato que faltava lá, título novo e nota dele
        let (Mudanca::Criar { item: novo }, Mudanca::Editar { id, campos }) = (&l.d.fila[1], &l.d.fila[2]) else { panic!() };
        assert!(!novo.contains_key("nota_maeda") && novo["id"] == so_aqui.id && *id == so_aqui.id);
        assert_eq!(campos.keys().collect::<Vec<_>>(), ["nota_rato"]);
        fs::remove_dir_all(&pasta).unwrap();
    }
}
