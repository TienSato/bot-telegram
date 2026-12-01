'use strict';
document.querySelectorAll('[data-password-toggle]').forEach(button => {
  button.addEventListener('click', () => {
    const field = document.getElementById(button.dataset.passwordToggle);
    if (!field) return;
    const show = field.type === 'password';
    field.type = show ? 'text' : 'password';
    button.setAttribute('aria-pressed', String(show));
    button.setAttribute('aria-label', show ? 'Ẩn mật khẩu' : 'Hiện mật khẩu');
  });
});
const menuToggle = document.querySelector('[data-menu-toggle]');
if (menuToggle) menuToggle.addEventListener('click', () => {
  const open = document.body.classList.toggle('nav-open');
  menuToggle.setAttribute('aria-expanded', String(open));
  menuToggle.setAttribute('aria-label', open ? 'Đóng điều hướng' : 'Mở điều hướng');
});
document.addEventListener('keydown', event => {
  if (event.key === 'Escape') {
    document.body.classList.remove('nav-open');
    menuToggle?.setAttribute('aria-expanded', 'false');
  }
});
function openTarget() {
  if (!location.hash) return;
  const target = document.getElementById(location.hash.slice(1));
  if (target?.tagName === 'DETAILS') target.open = true;
}
openTarget();
window.addEventListener('hashchange', openTarget);
document.querySelectorAll('form[method="post"]').forEach(form => {
  form.addEventListener('submit', () => {
    const validationStatus = form.querySelector('[data-validation-status]');
    if (validationStatus) validationStatus.hidden = false;
    form.querySelectorAll('button[type="submit"],button:not([type])').forEach(button => {
      button.disabled = true;
      button.setAttribute('aria-busy', 'true');
      button.classList.add('is-submitting');
    });
  });
});
window.addEventListener('pageshow', () => {
  document.querySelectorAll('[data-validation-status]').forEach(status => {
    status.hidden = true;
  });
  document.querySelectorAll('.is-submitting').forEach(button => {
    button.disabled = false;
    button.removeAttribute('aria-busy');
    button.classList.remove('is-submitting');
  });
});
// Bulk selection uses each checkbox's native form association, including inputs
// outside the bulk form. Selection never submits or changes permissions itself.
document.querySelectorAll('[data-select-all]').forEach(controller => {
  const formId = controller.dataset.selectAll;
  const form = document.getElementById(formId);
  if (!(form instanceof HTMLFormElement)) return;
  const records = Array.from(document.querySelectorAll('input[type="checkbox"][name^="pick_"]'))
    .filter(input => input.form === form && !input.disabled);
  const counters = Array.from(document.querySelectorAll('[data-selected-count]'))
    .filter(counter => counter.dataset.selectedCount === formId);
  const update = () => {
    const count = records.filter(input => input.checked).length;
    controller.checked = records.length > 0 && count === records.length;
    controller.indeterminate = count > 0 && count < records.length;
    controller.disabled = records.length === 0;
    counters.forEach(counter => {
      counter.textContent = count ? `Đã chọn ${count} bản ghi` : 'Chưa chọn bản ghi';
    });
  };
  controller.addEventListener('change', () => {
    records.forEach(input => { input.checked = controller.checked; });
    update();
  });
  records.forEach(input => input.addEventListener('change', update));
  form.addEventListener('reset', () => setTimeout(update, 0));
  window.addEventListener('pageshow', update);
  update();
});
