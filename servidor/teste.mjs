// Sobe o servidor de verdade neste PC, com códigos e dados de mentira: npm run teste
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const PORTA = 8791, URL_BASE = `127.0.0.1:${PORTA}`;
const pasta = mkdtempSync(join(tmpdir(), 'ratoflix-'));
const codigo = { rato: randomBytes(16).toString('hex'), maeda: randomBytes(16).toString('hex') };
const hash = c => createHash('sha256').update(c).digest('hex');
const esperar = ms => new Promise(r => setTimeout(r, ms));

let processo, saida = '';
async function ligar() {
  processo = spawn(process.execPath, ['servidor.js'], {
    cwd: import.meta.dirname,
    env: { ...process.env, PORT: PORTA, ENDERECO: '127.0.0.1', PASTA: pasta, HASH_RATO: hash(codigo.rato), HASH_MAEDA: hash(codigo.maeda) },
  });
  for (const s of [processo.stdout, processo.stderr]) s.on('data', d => saida += d);
  for (let k = 0; k < 100; k++) {
    try { await fetch(`http://${URL_BASE}/saude`); return; } catch { await esperar(100); }
  }
  throw new Error('o servidor não subiu');
}
const desligar = () => processo.kill('SIGKILL'); // de propósito sem aviso, como numa queda de luz

const mudar = async (quem, corpo, extra = {}) => {
  const r = await fetch(`http://${URL_BASE}/mudar`, {
    method: 'POST', body: typeof corpo === 'string' ? corpo : JSON.stringify(corpo),
    headers: { ...(quem && { Authorization: `Bearer ${codigo[quem] ?? quem}` }), ...extra },
  });
  return { status: r.status, ...(await r.json()) };
};
const editar = (quem, id, campos, extra) => mudar(quem, { acao: 'editar', id, campos }, extra);
async function ouvir(quem, desde = 0) {
  const ws = new WebSocket(`ws://${URL_BASE}/tempo-real?desde=${desde}`, { headers: { Authorization: `Bearer ${codigo[quem]}` } });
  const fila = [], espera = [];
  ws.onmessage = m => (espera.shift() ?? (x => fila.push(x)))(m.data);
  await new Promise((ok, erro) => { ws.onopen = ok; ws.onerror = () => erro(new Error('conexão recusada')); });
  const crua = () => fila.length ? Promise.resolve(fila.shift())
    : Promise.race([new Promise(r => espera.push(r)), esperar(5000).then(() => { throw new Error('nenhum aviso chegou'); })]);
  return { ws, fila, crua, proxima: async () => JSON.parse(await crua()) };
}

const recusaSubir = extra => new Promise(r => spawn(process.execPath, ['servidor.js'], { cwd: import.meta.dirname, stdio: 'ignore',
  env: { ...process.env, PORT: 8792, PASTA: pasta, HASH_RATO: hash('a'), HASH_MAEDA: hash('b'), ...extra } }).on('exit', c => r(c !== 0)));

const A = { id: 1001, titulo: 'Filme A', tipo: 'Filme', status: 'Visto', imdb_id: 'tt0000001', nota_rato: 8, nota_maeda: 9.5, comentario_maeda: 'da maeda' };
const B = { id: 1002, titulo: 'Série B', tipo: 'Série', status: 'Quero ver' };

try {
  await ligar();

  // Sem volume ou sem códigos, nem sobe: evita perder a lista ou deixar aberto.
  assert.ok(await recusaSubir({ RAILWAY_ENVIRONMENT_ID: 'x' }));
  assert.ok(await recusaSubir({ HASH_MAEDA: '' }));
  assert.ok(await recusaSubir({ HASH_MAEDA: hash('a') }));

  // Sem código certo, nada.
  for (const quem of [null, 'x'.repeat(32), 'curto']) assert.equal((await mudar(quem, { acao: 'apagar', id: 1 })).status, 401);
  await assert.rejects(ouvir('ninguem'));
  const eu = await fetch(`http://${URL_BASE}/eu`, { headers: { Authorization: `Bearer ${codigo.maeda}` } });
  assert.deepEqual(await eu.json(), { perfil: 'maeda' });

  // Importação: só o rato, só uma vez, tudo ou nada.
  assert.equal((await mudar('maeda', { acao: 'importar', itens: [A] })).status, 403);
  assert.equal((await mudar('rato', { acao: 'importar', itens: [A, { ...B, imdb_id: 'tt0000001' }] })).status, 400);
  assert.equal((await mudar('rato', { acao: 'importar', itens: [A, B] })).importados, 2);
  assert.equal((await mudar('rato', { acao: 'importar', itens: [A, B] })).status, 409);

  // Os dois conectados recebem a lista, e a mudança de um chega no outro.
  const rato = await ouvir('rato'), maeda = await ouvir('maeda');
  const inicio = await rato.proxima(); await maeda.proxima();
  assert.equal(inicio.completo, true);
  assert.equal(inicio.itens.length, 2);
  assert.equal(inicio.itens[0].comentario_maeda, 'da maeda');
  const t0 = performance.now();
  assert.equal((await editar('maeda', 1002, { nota_maeda: 7.5, comentario_maeda: 'gostei 🐰' })).status, 200);
  const aviso = await rato.proxima(); await maeda.proxima();
  const demora = Math.round(performance.now() - t0);
  assert.deepEqual([aviso.completo, aviso.itens.length, aviso.itens[0].nota_maeda, aviso.itens[0].comentario_maeda], [false, 1, 7.5, 'gostei 🐰']);

  // Um não mexe no que é do outro, nem escondido no meio de um campo permitido.
  assert.equal((await editar('rato', 1002, { nota_maeda: 1 })).status, 403);
  assert.equal((await editar('rato', 1002, { status: 'Visto', comentario_maeda: '' })).status, 403);
  assert.equal((await editar('maeda', 1001, { nota_rato: null })).status, 403);
  assert.equal((await editar('rato', 1002, { nota_maeda: 1 }, { perfil: 'maeda', 'X-Perfil': 'maeda' })).status, 403);
  assert.equal((await mudar('rato', { acao: 'criar', item: { ...B, id: 1003, nota_maeda: 1 } })).status, 403);

  // Lixo é recusado.
  for (const campos of [{ nota_rato: 10.5 }, { nota_rato: '8' }, { titulo: '  ' }, { status: 'x' }, { id: 5 }, { imdb_id: 'tt0000009' },
    { comentario_rato: 'a'.repeat(5001) }, { __proto__x: 1 }, { toString: 1 }, null, []])
    assert.equal((await editar('rato', 1002, campos)).status, 400, JSON.stringify(campos));
  assert.equal((await mudar('rato', '{quebrado')).status, 400);
  assert.equal((await mudar('rato', { acao: 'outra' })).status, 400);
  assert.equal((await mudar('rato', 'x'.repeat(2_000_001))).status, 413);
  assert.equal((await editar('rato', 9999, { status: 'Visto' })).status, 404);

  // Nada disso gerou aviso. Mudar campos diferentes ao mesmo tempo mantém os dois.
  assert.equal(rato.fila.length, 0);
  await Promise.all([editar('rato', 1002, { nota_rato: 6 }), editar('maeda', 1002, { status: 'Assistindo' })]);
  await rato.proxima();
  const junto = (await rato.proxima()).itens[0];
  assert.deepEqual([junto.nota_rato, junto.nota_maeda, junto.status], [6, 7.5, 'Assistindo']);
  await editar('rato', 1002, { nota_rato: 6 }); // repetido: não vira mudança
  await esperar(200);
  assert.equal(rato.fila.length, 0);

  // Mesmo título adicionado pelos dois, e pedido repetido: um item só.
  const C = { ...B, id: 2001, titulo: 'C', imdb_id: 'tt0000003', nota_rato: 5, nota_maeda: null, comentario_maeda: '' };
  assert.equal((await mudar('rato', { acao: 'criar', item: C })).item.id, 2001);
  assert.equal((await mudar('rato', { acao: 'criar', item: C })).item.id, 2001);
  assert.equal((await mudar('maeda', { acao: 'criar', item: { ...B, id: 2002, imdb_id: 'tt0000003' } })).item.id, 2001);
  const depoisDoC = (await rato.proxima()).versao;

  // Sinal de vida.
  rato.ws.send('ping');
  assert.equal(await rato.crua(), 'pong');

  // Um PC desligado perde avisos, o servidor reinicia, e ele recebe só o que faltou.
  rato.ws.close(); maeda.ws.close();
  assert.equal((await mudar('maeda', { acao: 'apagar', id: 1001 })).status, 200);
  assert.equal((await mudar('maeda', { acao: 'apagar', id: 1001 })).status, 200);
  assert.equal((await editar('rato', 1001, { nota_rato: 1 })).status, 404);
  desligar(); await esperar(1000); await ligar();
  const volta = await (await ouvir('rato', depoisDoC)).proxima();
  assert.deepEqual([volta.completo, volta.itens], [false, [{ id: 1001, apagado: true }]]);
  const tudo = await (await ouvir('maeda', 999999)).proxima();
  assert.equal(tudo.completo, true);
  assert.deepEqual(tudo.itens.filter(i => !i.apagado).map(i => i.titulo).sort(), ['C', 'Série B']);
  // Apagou, pode adicionar de novo.
  assert.equal((await mudar('maeda', { acao: 'criar', item: { ...B, id: 3001, imdb_id: 'tt0000001' } })).item.id, 3001);

  console.log(`tudo certo. Aviso de uma pessoa para a outra, neste PC: ${demora} ms`);
} catch (e) {
  console.error(e, '\n--- servidor ---\n', saida.slice(-3000));
  process.exitCode = 1;
} finally {
  desligar();
  await esperar(500);
  rmSync(pasta, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
  process.exit();
}
