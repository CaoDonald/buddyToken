// 临时验证脚本：检查看板新增的「日均 Token」卡片（不删除，用完保留）
const { chromium } = require('playwright');

(async () => {
  const browser = await chromium.launch({
    headless: true,
    executablePath: 'C:/Program Files/Google/Chrome/Application/chrome.exe',
  });
  const page = await browser.newPage();
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.goto('file:///D:/develop/workbuddy/buddyToken/workbuddy-token.html', { waitUntil: 'load' });
  await page.waitForSelector('#kpis .kpi', { timeout: 60000 });

  const cards = await page.$$eval('#kpis .kpi', els => els.map(el => ({
    label: el.querySelector('.kpi-label').textContent.trim(),
    value: el.querySelector('.kpi-value').textContent.trim(),
    sub: el.querySelector('.kpi-sub').textContent.trim(),
  })));

  console.log('=== KPI 卡片 ===');
  cards.forEach(c => console.log(`${c.label} | ${c.value} | ${c.sub}`));

  const card = cards.find(c => c.label === '日均 Token');
  if (!card) throw new Error('未找到「日均 Token」卡片');

  // 页面内直接取 computeStats 的口径做交叉核对
  const expect = await page.evaluate(() => {
    const s = computeStats(getFiltered());
    return { tokenTot: s.tokenTot, days: s.days, tokenDailyAvg: s.tokenDailyAvg, fmt: fmtTok(s.tokenDailyAvg) };
  }).catch(e => ({ err: e.message }));

  console.log('=== 期望值 ===');
  console.log(JSON.stringify(expect));
  console.log('=== 页面错误 ===');
  console.log(errors.length ? errors.join('\n') : '(无)');

  if (!expect.err && card.value !== expect.fmt) {
    throw new Error(`卡片值 ${card.value} 与期望 ${expect.fmt} 不一致`);
  }
  if (!/总量 ÷ \d+ 天/.test(card.sub)) {
    throw new Error(`副标题口径不对: ${card.sub}`);
  }
  console.log('✅ 验证通过');
  await browser.close();
})().catch(e => { console.error('❌ 验证失败:', e.message); process.exit(1); });
