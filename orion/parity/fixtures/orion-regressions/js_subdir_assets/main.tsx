import logo from "./img/logo.svg";
import dot from "./img/deep/dot.svg";
import data from "./img/data.json";
import local from "./local.svg";

export const A = () => <img src="./img/photo.png" />;
export const u = new URL("./img/data.bin", import.meta.url);
export const all = [logo, dot, data, local];
