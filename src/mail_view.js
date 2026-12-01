"use strict";
try { window.Telegram?.WebApp?.ready(); window.Telegram?.WebApp?.expand(); } catch (_) {}
const copy = document.querySelector('[data-copy-code]');
copy?.addEventListener('click', async () => {
  const text = document.getElementById('code')?.textContent?.trim();
  if (!text) return;
  let ok = false;
  try { await navigator.clipboard.writeText(text); ok = true; } catch (_) {
    const field = document.createElement('textarea');
    field.value = text; field.style.position = 'fixed'; field.style.opacity = '0';
    document.body.appendChild(field); field.select();
    try { ok = document.execCommand('copy'); } catch (_) {}
    field.remove(); copy.focus();
  }
  copy.textContent = ok ? 'Đã copy' : 'Thử lại';
  document.querySelector('.copy-status').textContent = ok ? 'Đã sao chép mã xác nhận' : 'Chưa sao chép được mã';
  window.setTimeout(() => { copy.textContent = 'Copy'; }, 1500);
});
