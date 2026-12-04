// 临时脚本：查公司网关当前可用模型清单（只读，不输出 key）
const fs = require('fs');
const path = require('path');
const os = require('os');
const cfg = JSON.parse(fs.readFileSync(path.join(os.homedir(), '.codebuddy', 'models.json'), 'utf8'));
const model = cfg.models.find((m) => m.id === 'deepseek-v4.1-flash');
const base = model.url.replace(/\/v1\/chat\/completions\/?$/, '');

async function get(p) {
  const res = await fetch(base + p, {
    headers: { 'Authorization': 'Bearer ' + model.apiKey },
    signal: AbortSignal.timeout(30000),
  });
  const t = await res.text();
  return { status: res.status, body: t };
}

(async () => {
  for (const p of ['/v1/models', '/api/pricing']) {
    try {
      const r = await get(p);
      console.log(`\n===== GET ${p} => HTTP ${r.status} =====`);
      console.log('原始返回:', r.body.slice(0, 3000));
      try {
        const o = JSON.parse(r.body);
        const ids = (o.data || []).map((x) => x.id || x.model_name);
        console.log('模型清单:', JSON.stringify(ids));
      } catch { /* 上面已打印原文 */ }
    } catch (e) {
      console.log(`\n===== GET ${p} 失败: ${e.message} =====`);
    }
  }
  console.log('\n查清单完成。脚本保留未删除。');
})();
