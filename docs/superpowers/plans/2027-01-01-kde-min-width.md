# KDE minimum-width swap (#351)

Design: preserve the requested origin and original settlement offer. For a resizeable KWin window, avoid requesting a width below its advertised minimum. Do not change layout or bindings.

- [x] Replay the seven captured frames through ShowAndMove in kwin-retry.test.mjs. Verify refusal leaves the neighbor behind before the fix.
- [x] Adjust the final frame write in main.qml and assert both frame positions and receipts.
- [x] Run the Node bridge suite, workspace checks and available native checks. Review the diff independently.
