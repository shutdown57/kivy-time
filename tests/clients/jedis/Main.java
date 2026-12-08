// Jedis with RESP3 (HELLO 3 on connect).
import redis.clients.jedis.*;
import redis.clients.jedis.commands.ProtocolCommand;
import java.nio.charset.StandardCharsets;

public class Main {
  public static void main(String[] a) {
    String[] hp = System.getenv("KIVY_TIME_RESP").split(":");
    var cfg = DefaultJedisClientConfig.builder().protocol(RedisProtocol.RESP3).build();
    try (var j = new Jedis(new HostAndPort(hp[0], Integer.parseInt(hp[1])), cfg)) {
      if (!"PONG".equals(j.ping())) throw new RuntimeException("ping");
      ProtocolCommand set = () -> "KT.SET".getBytes(StandardCharsets.UTF_8);
      j.sendCommand(set, "clients/jedis", "+1h", "VALUE", "java");
      String t = j.get("clients/jedis");
      if (t == null || !t.startsWith("20")) throw new RuntimeException("get: " + t);
      System.out.println("jedis ok " + t);
    }
  }
}
