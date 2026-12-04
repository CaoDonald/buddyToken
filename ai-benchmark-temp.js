// 临时脚本：用本仓库真实代码当考题，实测浪潮deepseek 的读代码/写代码能力
// 只用公司付费端点（models.json 里 deepseek-v4.1-flash），不碰官方自费 key
// 用完不删除（遵守全局 no-delete 规则）
const fs = require('fs');
const path = require('path');
const os = require('os');

const cfgPath = path.join(os.homedir(), '.codebuddy', 'models.json');
const cfg = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
const model = cfg.models.find((m) => m.id === 'deepseek-v4.1-flash');
if (!model) { console.error('没找到浪潮模型配置'); process.exit(1); }

const lines = fs.readFileSync(path.join(__dirname, 'scan-core.js'), 'utf8').split(/\r?\n/);
const snippetAB = lines.slice(14, 44).join('\n');      // toDate / pick / validLatency
const snippetB = lines.slice(28, 44).join('\n');       // pick / validLatency（风格参考）

async function ask(prompt, label) {
  const t0 = Date.now();
  let res;
  try {
    res = await fetch(model.url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'Authorization': 'Bearer ' + model.apiKey },
      body: JSON.stringify({
        model: model.id,
        messages: [{ role: 'user', content: prompt }],
        max_tokens: 65536,
        temperature: 0,
      }),
      signal: AbortSignal.timeout(180000),
    });
  } catch (e) {
    console.log(`\n===== ${label} =====\n请求失败: ${e.message}`);
    return null;
  }
  const ms = Date.now() - t0;
  const text = await res.text();
  let data;
  try { data = JSON.parse(text); }
  catch { console.log(`\n===== ${label} =====\nHTTP ${res.status} 非 JSON: ${text.slice(0, 600)}`); return null; }
  if (!res.ok) {
    console.log(`\n===== ${label} =====\nHTTP ${res.status}: ${JSON.stringify(data).slice(0, 1000)}`);
    return null;
  }
  const ch = (data.choices && data.choices[0]) || {};
  const msg = ch.message || {};
  const u = data.usage || {};
  console.log(`\n===== ${label} =====`);
  console.log(`耗时 ${ms}ms | 返回model=${data.model} | prompt=${u.prompt_tokens} completion=${u.completion_tokens} reasoning=${(u.completion_tokens_details || {}).reasoning_tokens} finish=${ch.finish_reason}`);
  console.log('--- 回答 ---');
  console.log(msg.content || '(正文为空)');
  return msg.content || '';
}

const promptA = `下面是一段从真实 Node.js 项目里截取的代码：\n\n${snippetAB}\n\n请只回答两个问题，不要复述代码：\n1. validLatency 为什么把有效窗口设在 0.5 秒 ~ 1 小时之间？窗口外返回 0，调用方拿到 0 会怎么理解？\n2. toDate 里为什么 ts > 1e11 才乘 1000？字符串时间戳为什么要 replace('Z','+00:00')？`;

const promptB = `下面是一个真实 Node.js 项目的工具函数风格参考：\n\n${snippetB}\n\n请照这个风格，写一个纯函数 sameLocalDay(a, b)：\n- 判断两个时间戳是否落在同一个「本地自然日」（用本地时区的年月日比较）\n- 入参可能是 number（秒级或毫秒级时间戳）、ISO 日期字符串、或 null/undefined\n- 秒级时间戳要能被识别（10 位、数值 < 1e11，需乘 1000 再转 Date）\n- 任一入参为 null/undefined 时返回 false\n- 不引入任何依赖、不要 require，只输出这一个函数\n\n严格要求：只输出 JavaScript 代码，用 \`\`\`js 和 \`\`\` 包裹，不要任何解释文字，不要输出示例调用。`;

(async () => {
  const ansA = await ask(promptA, 'A：读代码（能力基线）');

  const ansB = await ask(promptB, 'B：照风格补函数（写代码正确性）');
  if (ansB) {
    const m = ansB.match(/```(?:js|javascript)?\s*([\s\S]*?)```/);
    if (!m) {
      console.log('\n[B 验证] 没能从回答里提取出 ```js 代码块 —— 未按输出格式要求作答');
    } else {
      const code = m[1];
      let fn;
      try {
        fn = new Function(code + '\nreturn typeof sameLocalDay === "function" ? sameLocalDay : null;')();
      } catch (e) {
        console.log('\n[B 验证] 代码无法执行：' + e.message);
        console.log('提取到的代码：\n' + code);
      }
      if (fn) {
        const cases = [
          ['同日不同时刻', () => fn(new Date(2026, 10, 24, 1, 0).getTime(), new Date(2026, 10, 24, 23, 0).getTime()), true],
          ['跨本地午夜', () => fn(new Date(2026, 10, 24, 23, 0).getTime(), new Date(2026, 10, 25, 0, 30).getTime()), false],
          ['秒级时间戳(10位)', () => fn(Math.floor(new Date(2026, 10, 24, 1, 0).getTime() / 1000), Math.floor(new Date(2026, 10, 24, 23, 0).getTime() / 1000)), true],
          ['一个入参为 null', () => fn(null, new Date(2026, 10, 24, 1, 0).getTime()), false],
          ['无时区 ISO 字符串同日', () => fn('2026-11-24T01:00:00', '2026-11-24T23:00:00'), true],
          ['毫秒+字符串混合同一时刻', () => fn(new Date(2026, 10, 24, 10, 0).getTime(), '2026-11-24T10:00:00'), true],
        ];
        console.log('\n[B 验证] 把模型输出的代码真跑起来（本地时区 = ' + Intl.DateTimeFormat().resolvedOptions().timeZone + '）：');
        let pass = 0;
        for (const [name, run, want] of cases) {
          let got;
          try { got = run(); } catch (e) { got = '抛异常:' + e.message; }
          const ok = got === want;
          if (ok) pass++;
          console.log(`  ${ok ? 'PASS' : 'FAIL'}  ${name}: 期望 ${want}, 实际 ${got}`);
        }
        console.log(`  => ${pass}/${cases.length} 通过`);
      }
    }
  }
  console.log('\n完成。临时脚本 ai-benchmark-temp.js 保留未删除。');
})();
