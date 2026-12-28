export function showModalDialog(dialog: HTMLDialogElement): void {
  if (dialog.open) {
    return;
  }
  if (typeof dialog.showModal === "function") {
    dialog.showModal();
  } else {
    dialog.setAttribute("open", "");
  }
}

export function closeModalDialog(dialog: HTMLDialogElement): void {
  if (dialog.open) {
    dialog.close();
  }
}
