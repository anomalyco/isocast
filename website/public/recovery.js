// Visible failure surface for the site preview. The static poster is restored
// behind the prompt so a panic or an unavailable WebGL2 fallback never leaves
// a blank page after the app became ready.

export const FAILURE_MESSAGE = 'Preview unavailable';
export const RETRY_LABEL = 'Retry';

export function revealFailure(ui, onRetry) {
    const { poster, progress, pill, pillText, pillBtn } = ui;
    if (progress) progress.hidden = true;
    if (poster) poster.hidden = false;
    if (pill) pill.hidden = false;
    if (pillText) pillText.textContent = FAILURE_MESSAGE;
    if (pillBtn) {
        pillBtn.textContent = RETRY_LABEL;
        pillBtn.hidden = false;
        pillBtn.onclick = () => {
            pillBtn.hidden = true;
            onRetry?.();
        };
    }
}
