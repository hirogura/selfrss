import Fastify from 'fastify';
import fastifyStatic from '@fastify/static';
import fastifyCors from '@fastify/cors';
import { join, dirname } from 'path';
import { fileURLToPath } from 'url';
import cron from 'node-cron';
import routes from './routes.js';
import { existsSync, readFileSync } from 'fs';
import { execFile } from 'child_process';

// 旧 Node 版からの自動移行: unit が Node 起動で Rust バイナリがあれば、
// サンドボックス外の transient unit 経由で unit を書き換えて再起動する。
// アップデート1回（pull→再起動）で Rust 版へ移行が完了する。
try {
  const service = process.env.SELFRSS_SERVICE || 'selfrss';
  const unitPath = '/etc/systemd/system/' + service + '.service';
  const binPath = join(__dirname, '..', 'rust', 'selfrss');
  const scriptPath = join(__dirname, '..', 'deploy', 'migrate-to-rust.sh');
  if (existsSync(unitPath) && existsSync(binPath) && existsSync(scriptPath)) {
    const execLine = readFileSync(unitPath, 'utf8').split('\n').find(l => l.startsWith('ExecStart=')) || '';
    if (execLine.includes('node') && !execLine.includes(binPath)) {
      console.log('Rust版への自動移行を開始します');
      execFile('systemd-run', ['--unit=' + service + '-rust-migrate', '--collect', '/bin/bash', scriptPath, service, binPath], (err) => {
        if (err) console.error('Rust版への自動移行に失敗しました（Node版で継続します）:', err.message);
      });
    }
  }
} catch (e) { console.error('Rust版への自動移行チェックに失敗しました:', e.message); }
import { fetchAllFeeds } from './feed-fetcher.js';

const __dirname = dirname(fileURLToPath(import.meta.url));
const PORT = process.env.PORT || 3347;
const HOST = process.env.HOST || '0.0.0.0';
const app = Fastify({ logger: true });

await app.register(fastifyCors);
await app.register(fastifyStatic, { root: join(__dirname, '..', 'public') });
await app.register(routes, { prefix: '/api' });

app.addHook('onSend', async (req, reply, payload) => {
  if (req.url.startsWith('/api/')) {
    reply.header('Cache-Control', 'no-store, no-cache, must-revalidate');
    reply.header('Pragma', 'no-cache');
    reply.header('Expires', '0');
  }
  return payload;
});

app.setNotFoundHandler((req, reply) => {
  if (req.url.startsWith('/api/')) return reply.code(404).send({ error: 'Not found' });
  return reply.sendFile('index.html');
});

cron.schedule('*/30 * * * *', async () => {
  app.log.info('Cron: 全フィードを更新中');
  try { await fetchAllFeeds(); } catch (e) { app.log.error(e); }
});

await app.listen({ port: PORT, host: HOST });
console.log('selfrss running at http://' + HOST + ':' + PORT);
