/** WebKit can deliver the final input on either side of compositionend. */
export class ApplicationIme {
  composing = false;
  private trailing: string | null = null;

  reset() {
    this.composing = false;
    this.trailing = null;
  }

  begin() {
    this.composing = true;
    this.trailing = null;
  }

  end(text: string) {
    if (!this.composing) return null;
    this.composing = false;
    this.trailing = text;
    return text || null;
  }

  input(text: string, marked: boolean) {
    if (this.composing || marked) return null;
    const duplicate = text === this.trailing;
    this.trailing = null;
    return duplicate ? null : text || null;
  }
}
