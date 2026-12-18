package com.example.hello;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import org.junit.jupiter.api.Test;

class GreeterTest {
    @Test
    void buildsGreetingCard() {
        assertEquals("Hello, JDK 27!", Greeter.card("JDK 27"));
        assertTrue(Greeter.card("x").startsWith("Hello"));
    }
}
