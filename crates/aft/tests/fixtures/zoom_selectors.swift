struct DataRequest {}

extension DataRequest {
    /// Validates a status code.
    @discardableResult
    func validate(statusCode: Int) -> Int { statusCode }

    func validate(contentType value: String) -> String { value }

    func validate() {}
}

struct DownloadRequest {
    func validate() {}
    func resume() {}
}

struct Request {}

struct Session {
    struct RequestConvertible: URLRequestConvertible {
        func asURLRequest() throws -> String { return "nested" }
    }

    func task<T>(
        for input: String,
        using transform: (String) -> T
    ) -> T { transform(input) }

    func task(_ input: String, using transform: (String) -> Int) -> Int { transform(input) }

    func perform(_ request: Request) {}
    func perform(task: Int) {}
}

func check(using value: Int) {}
func check(using value: String) {}

protocol URLRequestConvertible {
    func asURLRequest() throws -> String
}

struct ConcreteRequest: URLRequestConvertible {
    func asURLRequest() throws -> String { return "concrete" }
}

struct Packet {
    func send() {}
}

struct Transport {
    struct Packet {
        func send() {}
    }
}

struct DataResponse {
    func _response<Serializer>(queue: String, using serializer: Serializer) {}
}

struct InitializerExample {
    init(using value: Int) {}
    init(using value: String) {}
}
