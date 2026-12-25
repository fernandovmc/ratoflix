// Servidor do Ratoflix: guarda a lista num SQLite e avisa os dois PCs quando algo muda.
import { createHash } from 'node:crypto';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { WebSocketServer } from 'ws';

const { env } = process;
// No Railway, o que não está num volume some a cada publicação. Melhor nem subir.
if (env.RAILWAY_ENVIRONMENT_ID && !env.RAILWAY_VOLUME_MOUNT_PATH) throw new Error('Falta o volume: sem ele a lista se perderia.');
const PASTA = env.RAILWAY_VOLUME_MOUNT_PATH ?? env.PASTA ?? '.';

// Quem pode entrar. As variáveis guardam só o SHA-256 de cada código de convite.
const PERFIS = new Map([[env.HASH_RATO, 'rato'], [env.HASH_MAEDA, 'maeda']]);
if (PERFIS.size !== 2 || ![...PERFIS.keys()].every(h => /^[0-9a-f]{64}$/.test(h))) throw new Error('Faltam HASH_RATO e HASH_MAEDA.');
const MAX_CORPO = 2_000_000;

class Recusa extends Error {
  constructor(status, erro) { super(erro); this.status = status; }
}
const exigir = (ok, erro, status = 400) => { if (!ok) throw new Recusa(status, erro); };

function perfilDe(pedido) {
  const codigo = /^Bearer ([\w-]{20,100})$/.exec(pedido.headers.authorization ?? '')?.[1];
  return codigo && PERFIS.get(createHash('sha256').update(codigo).digest('hex'));
}

// ---- Regras dos campos: as mesmas do app ----

const letras = (v, max) => typeof v === 'string' && [...v].length <= max;
const nota = v => v === null || (typeof v === 'number' && v >= 0 && v <= 10);
const CAMPOS = {
  titulo: v => letras(v, 200) && v.trim() !== '',
  tipo: v => ['Filme', 'Série', 'Anime'].includes(v),
  status: v => ['Quero ver', 'Assistindo', 'Visto'].includes(v),
  nota_rato: nota,
  nota_maeda: nota,
  comentario_rato: v => letras(v, 5000),
  comentario_maeda: v => letras(v, 5000),
  ano: v => v === null || (Number.isInteger(v) && v >= 0 && v <= 65535),
  descricao: v => letras(v, 20000),
  generos: v => Array.isArray(v) && v.length <= 20 && v.every(g => letras(g, 60)),
};
const VAZIO = {
  nota_rato: null, nota_maeda: null, comentario_rato: '', comentario_maeda: '',
  ano: null, descricao: '', generos: [],
};
const objeto = v => typeof v === 'object' && v !== null && !Array.isArray(v);
const DONO = /^(?:nota|comentario)_(\w+)$/;

/** Confere cada campo. `perfil` null = importação, a única que traz nota dos dois. */
function conferir(campos, perfil) {
  exigir(objeto(campos), 'Campos inválidos.');
  for (const [nome, valor] of Object.entries(campos)) {
    exigir(Object.hasOwn(CAMPOS, nome), `Campo desconhecido: ${nome}.`);
    exigir(CAMPOS[nome](valor), `Valor inválido em ${nome}.`);
    const dono = DONO.exec(nome)?.[1];
    const meu = !perfil || !dono || dono === perfil;
    exigir(meu, `Só ${dono} muda a própria nota e o próprio comentário.`, 403);
  }
  return campos;
}

function conferirNovo(item, perfil) {
  exigir(objeto(item), 'Título inválido.');
  const { id, imdb_id = null, ...campos } = item;
  exigir(Number.isSafeInteger(id) && id > 0, 'Id inválido.');
  exigir(imdb_id === null || (typeof imdb_id === 'string' && /^tt\d{5,12}$/.test(imdb_id)), 'Id do IMDb inválido.');
  for (const nome of ['titulo', 'tipo', 'status']) exigir(nome in campos, `Falta ${nome}.`);
  // Num item novo, a parte do outro pode vir vazia, mas nunca preenchida.
  for (const nome of Object.keys(VAZIO)) if (campos[nome] === VAZIO[nome]) delete campos[nome];
  return { id, imdb_id, ...VAZIO, ...conferir(campos, perfil) };
}

// ---- Banco ----

const db = new DatabaseSync(join(PASTA, 'ratoflix.db'));
db.exec(`
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = FULL;
  -- Apagado continua na tabela: é assim que um PC desligado fica sabendo depois.
  CREATE TABLE IF NOT EXISTS itens (
    id INTEGER PRIMARY KEY, imdb_id TEXT, versao INTEGER NOT NULL, apagado INTEGER NOT NULL DEFAULT 0, dados TEXT NOT NULL);
  CREATE UNIQUE INDEX IF NOT EXISTS sem_repetir ON itens (imdb_id) WHERE apagado = 0 AND imdb_id IS NOT NULL;
  CREATE INDEX IF NOT EXISTS por_versao ON itens (versao);
  -- Conversa e novidades: quem disse ou fez o quê, na ordem.
  CREATE TABLE IF NOT EXISTS eventos (
    id INTEGER PRIMARY KEY AUTOINCREMENT, uid TEXT UNIQUE, de TEXT NOT NULL, acao TEXT NOT NULL, quando INTEGER NOT NULL, dados TEXT NOT NULL);
`);
const maiorVersao = db.prepare('SELECT COALESCE(MAX(versao), 0) AS v FROM itens');
const porId = db.prepare('SELECT * FROM itens WHERE id = ?');
const porImdb = db.prepare('SELECT * FROM itens WHERE imdb_id = ? AND apagado = 0');
const depoisDe = db.prepare('SELECT * FROM itens WHERE versao > ? ORDER BY versao');
const guardar = db.prepare(`INSERT INTO itens (id, imdb_id, versao, apagado, dados) VALUES (?, ?, ?, ?, ?)
  ON CONFLICT (id) DO UPDATE SET versao = excluded.versao, apagado = excluded.apagado, dados = excluded.dados`);

const versao = () => maiorVersao.get().v;
const linha = id => porId.get(id);
const paraFora = l => l.apagado ? { id: l.id, apagado: true } : JSON.parse(l.dados);
const gravar = (item, apagado = false) => guardar.run(item.id, item.imdb_id, versao() + 1, Number(apagado), JSON.stringify(item));
/** O app até a 3.1.1 não conhece o tipo Anime e pararia de sincronizar. */
const paraAntigo = i => i.tipo === 'Anime' ? { ...i, tipo: 'Série' } : i;
const novidades = (desde, completo, novo) => {
  const itens = depoisDe.all(desde).map(paraFora);
  return JSON.stringify({ versao: versao(), completo, itens: novo ? itens : itens.map(paraAntigo) });
};

const ultimoEvento = db.prepare('SELECT COALESCE(MAX(id), 0) AS id FROM eventos');
const eventoPorUid = db.prepare('SELECT * FROM eventos WHERE uid = ?');
const eventosDepois = db.prepare('SELECT * FROM eventos WHERE id > ? ORDER BY id');
// ponytail: o app recebe só o fim da conversa. Se fizer falta ler o começo, buscar por páginas.
const eventosRecentes = db.prepare(`
  SELECT * FROM (SELECT * FROM eventos WHERE acao = 'disse' ORDER BY id DESC LIMIT 500)
  UNION ALL SELECT * FROM (SELECT * FROM eventos WHERE acao <> 'disse' ORDER BY id DESC LIMIT 100) ORDER BY id`);
const novoEvento = db.prepare('INSERT INTO eventos (uid, de, acao, quando, dados) VALUES (?, ?, ?, ?, ?)');
const registrar = (de, acao, dados, uid = null) => novoEvento.run(uid, de, acao, Date.now(), JSON.stringify(dados));
const eventoParaFora = ({ dados, ...e }) => ({ ...e, ...JSON.parse(dados) });

/** Toda mudança pode chegar duas vezes (resposta perdida) sem estragar nada. */
function aplicar(perfil, mudanca) {
  exigir(objeto(mudanca), 'Pedido inválido.');
  switch (mudanca.acao) {
    case 'criar': {
      const novo = conferirNovo(mudanca.item, perfil);
      const igual = linha(novo.id)
        ?? porImdb.get(novo.imdb_id);
      // Os dois adicionaram o mesmo título: fica o primeiro, e o app troca o id dele por este.
      if (igual) return { item: paraFora(igual) };
      gravar(novo);
      registrar(perfil, 'adicionou', { item: novo.id, titulo: novo.titulo, tipo: novo.tipo, status: novo.status });
      return { item: novo };
    }
    case 'editar': {
      const campos = conferir(mudanca.campos, perfil);
      exigir(Number.isSafeInteger(mudanca.id), 'Id inválido.');
      const l = linha(mudanca.id);
      exigir(l && !l.apagado, 'Esse título não está mais na lista.', 404);
      const atual = JSON.parse(l.dados);
      const item = { ...atual, ...campos };
      if (JSON.stringify(item) === l.dados) return { item };
      gravar(item);
      // Só vira novidade o que a pessoa fez; capa, gênero e tradução o app completa sozinho.
      const nota = item[`nota_${perfil}`], comentario = item[`comentario_${perfil}`], feito = {};
      if (item.status !== atual.status) feito.status = item.status;
      if (nota !== null && nota !== atual[`nota_${perfil}`]) feito.nota = nota;
      if (comentario && comentario !== atual[`comentario_${perfil}`]) feito.comentou = true;
      if (Object.keys(feito).length) registrar(perfil, 'editou', { item: item.id, titulo: item.titulo, tipo: item.tipo, ...feito });
      return { item };
    }
    case 'apagar': {
      exigir(Number.isSafeInteger(mudanca.id), 'Id inválido.');
      const l = linha(mudanca.id);
      if (l && !l.apagado) {
        const item = JSON.parse(l.dados);
        gravar(item, true);
        registrar(perfil, 'apagou', { titulo: item.titulo, tipo: item.tipo });
      }
      return { item: { id: mudanca.id, apagado: true } };
    }
    case 'dizer': {
      const { uid, texto } = mudanca;
      exigir(typeof uid === 'string' && /^[\w-]{8,60}$/.test(uid), 'Mensagem sem identificação.');
      exigir(letras(texto, 2000) && texto.trim() !== '', 'A mensagem pode ter até 2000 letras.');
      if (!eventoPorUid.get(uid)) registrar(perfil, 'disse', { texto: texto.trim() }, uid);
      return { evento: eventoParaFora(eventoPorUid.get(uid)) };
    }
    case 'importar': {
      // Uma vez só, para subir a lista que já existia no PC do rato, com as notas dos dois.
      exigir(perfil === 'rato', 'Só o rato importa a lista.', 403);
      exigir(versao() === 0, 'O servidor já tem uma lista.', 409);
      exigir(Array.isArray(mudanca.itens) && mudanca.itens.length <= 5000, 'Lista inválida.');
      const itens = mudanca.itens.map(i => conferirNovo(i, null));
      exigir(new Set(itens.map(i => i.id)).size === itens.length, 'Id repetido.');
      const imdb = itens.map(i => i.imdb_id).filter(Boolean);
      exigir(new Set(imdb).size === imdb.length, 'Título repetido.');
      for (const i of itens) gravar(i);
      return { importados: itens.length };
    }
    default:
      throw new Recusa(400, 'Ação desconhecida.');
  }
}

/** Tudo aqui é síncrono: um pedido termina antes de o próximo começar. */
function mudar(perfil, mudanca) {
  const antes = versao(), antesEvento = ultimoEvento.get().id;
  db.exec('BEGIN IMMEDIATE');
  let corpo;
  try {
    corpo = aplicar(perfil, mudanca);
    db.exec('COMMIT');
  } catch (e) {
    db.exec('ROLLBACK');
    throw e;
  }
  if (versao() > antes) {
    const aviso = novidades(antes, false, true), antigo = novidades(antes, false, false);
    for (const ws of ouvintes.clients) ws.send(ws.novo ? aviso : antigo, () => {}); // quem caiu recebe ao voltar
  }
  const eventos = eventosDepois.all(antesEvento);
  if (eventos.length) {
    const aviso = JSON.stringify({ completo: false, eventos: eventos.map(eventoParaFora) });
    for (const ws of ouvintes.clients) if (ws.novo) ws.send(aviso, () => {});
  }
  return corpo;
}

// ---- Rede ----

async function lerCorpo(pedido) {
  const partes = [];
  let tamanho = 0;
  for await (const p of pedido) {
    tamanho += p.length;
    if (tamanho <= MAX_CORPO) partes.push(p); // o resto é lido e jogado fora
  }
  exigir(tamanho <= MAX_CORPO, 'Grande demais.', 413);
  try { return JSON.parse(Buffer.concat(partes).toString()); } catch { throw new Recusa(400, 'Pedido inválido.'); }
}

async function atender(pedido) {
  const rota = `${pedido.method} ${pedido.url.split('?')[0]}`;
  if (rota === 'GET /saude') return { ok: true };
  const perfil = perfilDe(pedido);
  exigir(perfil, 'Código inválido.', 401);
  if (rota === 'GET /eu') return { perfil };
  if (rota === 'POST /mudar') return mudar(perfil, await lerCorpo(pedido));
  throw new Recusa(404, 'Não existe.');
}

const servidor = createServer(async (pedido, resposta) => {
  let status = 200, corpo;
  try {
    corpo = await atender(pedido);
  } catch (e) {
    if (!(e instanceof Recusa)) console.error(e);
    status = e.status ?? 500;
    corpo = { erro: e instanceof Recusa ? e.message : 'Erro no servidor.' };
  }
  // Recusou antes de ler o corpo: não reaproveita a conexão.
  if (!pedido.complete) resposta.setHeader('Connection', 'close');
  resposta.writeHead(status, { 'Content-Type': 'application/json; charset=utf-8' }).end(JSON.stringify(corpo));
});

const ouvintes = new WebSocketServer({ noServer: true, maxPayload: 1024 });
servidor.on('upgrade', (pedido, conexao, cabeca) => {
  conexao.on('error', () => {});
  const recusar = motivo => conexao.end(`HTTP/1.1 ${motivo}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
  if (!perfilDe(pedido)) return recusar('401 Unauthorized');
  const [, rota, d, novo] = /^([^?]*)(?:\?desde=(\d{1,15})(&v=2)?)?$/.exec(pedido.url) ?? [];
  if (rota !== '/tempo-real') return recusar('404 Not Found');
  ouvintes.handleUpgrade(pedido, conexao, cabeca, ws => {
    ws.on('error', () => {});
    ws.on('message', m => { if (m.toString() === 'ping') ws.send('pong'); }); // o app só escuta por aqui
    // Quem está "à frente" conheceu outro banco: recebe tudo e recomeça.
    const desde = Number(d ?? 0), completo = desde === 0 || desde > versao();
    ws.novo = !!novo;
    ws.send(novidades(completo ? 0 : desde, completo, ws.novo));
    if (ws.novo) ws.send(JSON.stringify({ completo: true, eventos: eventosRecentes.all().map(eventoParaFora) }));
  });
});

// O Railway avisa antes de trocar de versão: fecha o banco direito.
for (const sinal of ['SIGTERM', 'SIGINT']) process.on(sinal, () => {
  for (const ws of ouvintes.clients) ws.terminate();
  servidor.close(() => { db.close(); process.exit(); });
  servidor.closeAllConnections();
});
servidor.listen(Number(env.PORT ?? 8791), env.ENDERECO ?? '::', () => console.log('no ar'));
