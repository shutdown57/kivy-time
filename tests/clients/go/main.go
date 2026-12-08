// go-redis v9: RESP3 by default, HELLO 3 then CLIENT SETINFO on connect.
package main

import (
	"context"
	"fmt"
	"os"
	"strings"

	"github.com/redis/go-redis/v9"
)

func main() {
	ctx := context.Background()
	r := redis.NewClient(&redis.Options{Addr: os.Getenv("KIVY_TIME_RESP")})
	if err := r.Ping(ctx).Err(); err != nil {
		panic(err)
	}
	if err := r.Do(ctx, "KT.SET", "clients/go-redis", "+1h", "VALUE", "go").Err(); err != nil {
		panic(err)
	}
	t, err := r.Get(ctx, "clients/go-redis").Result()
	if err != nil || !strings.HasPrefix(t, "20") {
		panic(fmt.Sprint("get: ", t, err))
	}
	fmt.Println("go-redis ok", t)
}
