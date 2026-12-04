package greet

import "example.com/smoke/go/greetpb"

func Hello() *greetpb.Greeting {
	return &greetpb.Greeting{Text: "hello"}
}
