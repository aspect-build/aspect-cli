package lib

import (
	_ "embed"
	"fmt"

	"example.com/m/util"
)

//go:embed data/*.txt
var data string

func F() { fmt.Println(util.X, data) }
