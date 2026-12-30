import { register } from "./registry";

export class Button {}

export class ButtonGroup {}

class Internal {}

export const BUTTON_SIZE = 3;

register("button", "button-group");
