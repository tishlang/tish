// MVP test: switch statement (JS equivalent of switch.tish; cases fall through, as in Tish — #782)
let x = 2;
switch (x) {
  case 1:
    console.log("one");
  case 2:
    console.log("two");
  case 3:
    console.log("three");
}
console.log("done");
let y = 99;
switch (y) {
  case 1:
    console.log("one");
  default:
    console.log("default");
}
console.log("end");
