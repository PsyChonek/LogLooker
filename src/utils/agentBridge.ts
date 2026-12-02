/** The `claude mcp add` command with its bearer token hidden, for display. */
export function maskToken(command: string): string {
  return command.replace(/(Bearer )[^"\s]+/g, '$1****');
}
